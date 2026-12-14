//! Answering a background fork's NATIVE prompt from two surfaces at once.
//!
//! A background fork (`claude --bg`, or a daemon fork) runs its
//! AskUserQuestion and approval dialogs on a hidden pty. `claude attach
//! <id>` opens a window onto that pty, and — proven 2026-09-02 on a
//! throwaway session — attach is BIDIRECTIONAL: keystrokes written to the
//! attach client's pty reach the fork's dialog and answer it. So one
//! native dialog serves both surfaces the user's law demands
//! ("双向推送，谁先抢答算谁的"):
//!   - LOCAL: a `gnome-terminal` running `claude attach <id>` — real keys.
//!   - PHONE: this module drives a headless `claude attach <id>` in a pty
//!     it owns and injects the chosen option's keystrokes.
//!
//! Whoever completes an answer first wins; the dialog is gone for the loser.
//!
//! This never stops or signals the fork or any TUI — it only opens a new
//! window and speaks to the fork the exact way a person at the keyboard
//! would. That is what makes it safe where the SIGSTOP takeover was not
//! (see the memory note `terminal-takeover-impossible`).

use anyhow::{anyhow, Context, Result};
use std::os::unix::io::RawFd;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// A fork id shortened for a window title, the way `claude` prints it.
fn short_id(session_id: &str) -> String {
    session_id.chars().take(8).collect()
}

/// The digits a person TYPES to pick 0-based `index`. Claude Code's
/// AskUserQuestion selector NUMBERS its options (`1. RED`, `2. GREEN`, …) and
/// typing the option's 1-based number selects it — VERIFIED live 2026-09-03 on
/// a real `claude attach` dialog (injected the digit for index 2 and the fork
/// answered "BLUE", the 3rd option). Arrow keys also navigate it, but typing
/// the number is ABSOLUTE: it does not depend on where any other attached
/// client left the highlight, which is exactly what the two-surface race
/// needs. An AskUserQuestion never has more than a handful of options, so the
/// number is a single digit.
pub(crate) fn option_digits(index: usize) -> Vec<u8> {
    (index + 1).to_string().into_bytes()
}

/// The full keystrokes to pick option `index`: its 1-based number, then
/// Enter, which submits the typed number. The phone injects single-select
/// only (approvals included — two options, allow/deny); multi-select keeps
/// the comma-reply path.
pub(crate) fn option_keystrokes(index: usize) -> Vec<u8> {
    let mut keys = option_digits(index);
    keys.push(b'\r');
    keys
}

// ---- the visible local window --------------------------------------------

/// Environment marker stamped on a window the DAEMON pops, so auto-close can
/// tell it apart from a `claude attach <short>` the USER opened to watch the
/// session. Only marked windows are closed — a window a person opened (and may
/// have answered in at the keyboard) is never yanked out from under them
/// (0.2.14 fix: 0.2.13 closed the user's own terminal after they answered in it).
pub(crate) const POPPED_MARKER: &str = "TINYCTB_ATTACH_POPPED=1";

/// The `gnome-terminal` argv that opens the fork's native dialog in a
/// window. Pure, so the wiring is testable without a display.
///
/// `claude attach` takes the SHORT 8-char job id (what `claude agents` prints as
/// `id`), NOT the full session UUID — passing the full UUID fails with "No job
/// matching …" and the attach exits immediately (the on-machine cause of both
/// the "flashing" local window and the phone-inject "no chrome" failure). So the
/// attach argument is `short_id(session_id)`.
///
/// The command is wrapped in `env <POPPED_MARKER> …` so the running
/// `claude attach` process carries the marker in its environ (its argv is
/// unchanged — `env` execs claude directly — so [`is_attach_client_argv`] still
/// matches). That marker is what lets [`close_attach_windows`] close only the
/// window the daemon popped, never one the user opened.
pub(crate) fn attach_window_argv(session_id: &str, claude_bin: &str) -> Vec<String> {
    vec![
        "--title".to_string(),
        format!("tinyCTB · 后台任务 {} 待答", short_id(session_id)),
        "--".to_string(),
        "env".to_string(),
        POPPED_MARKER.to_string(),
        claude_bin.to_string(),
        "attach".to_string(),
        short_id(session_id),
    ]
}

/// A hook or daemon may run under an environment that lost the X session;
/// fill in this machine's defaults for whatever is missing so the window
/// can reach the display.
fn fill_x_env(cmd: &mut Command) {
    let runtime_dir = std::env::var("XDG_RUNTIME_DIR")
        .unwrap_or_else(|_| format!("/run/user/{}", unsafe { libc::getuid() }));
    if std::env::var_os("DISPLAY").is_none() {
        cmd.env("DISPLAY", ":1");
    }
    if std::env::var_os("XAUTHORITY").is_none() {
        cmd.env("XAUTHORITY", format!("{runtime_dir}/gdm/Xauthority"));
    }
    if std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_none() {
        cmd.env(
            "DBUS_SESSION_BUS_ADDRESS",
            format!("unix:path={runtime_dir}/bus"),
        );
    }
}

/// The terminal emulator to pop. Tests point this at a stub via
/// TINYCTB_TEST_TERMINAL; production uses `gnome-terminal` (verified
/// available and able to launch from a clean daemon environment).
fn terminal_bin() -> PathBuf {
    #[cfg(test)]
    return PathBuf::from(
        std::env::var("TINYCTB_TEST_TERMINAL")
            .unwrap_or_else(|_| "/nonexistent/tinyctb-test-terminal-unset".to_string()),
    );
    #[cfg(not(test))]
    PathBuf::from("gnome-terminal")
}

/// The python-xlib focus helper, embedded so it ships with the binary (deploy
/// stays "build + copy the binary"). Written to the cache dir on use and run as
/// `python3 focus_attach.py <terminal> <args…>`; it snapshots the window list,
/// launches the terminal, and pulls the new window to the foreground with
/// keyboard focus — which a background daemon otherwise cannot get past Mutter's
/// focus-stealing prevention. See the module doc and `docs/approvals.md`.
#[cfg(not(test))]
const FOCUS_HELPER_PY: &str = include_str!("focus_attach.py");

/// Write the embedded focus helper to `~/.cache/tinyctb/focus_attach.py` (never
/// the code dir, never `/tmp`) and return its path. Rewrites only when the
/// on-disk copy differs, so concurrent pops don't thrash the file and an upgrade
/// still refreshes it. `None` if the cache dir can't be resolved or written —
/// the caller then pops the window WITHOUT focus assist.
#[cfg(not(test))]
fn materialize_focus_helper() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CACHE_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))?;
    let dir = base.join("tinyctb");
    std::fs::create_dir_all(&dir).ok()?;
    let path = dir.join("focus_attach.py");
    let fresh = std::fs::read(&path)
        .map(|c| c == FOCUS_HELPER_PY.as_bytes())
        .unwrap_or(false);
    if !fresh {
        // Publish atomically: write a UNIQUE temp then rename onto the path. A
        // plain truncating write could hand a CONCURRENT pop's python a
        // half-written script (parse fail → no window); rename(2) within the
        // same dir is atomic, so any reader sees a whole file (Sol review).
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let tmp = dir.join(format!(
            "focus_attach.py.{}.{}.tmp",
            std::process::id(),
            seq
        ));
        std::fs::write(&tmp, FOCUS_HELPER_PY).ok()?;
        if std::fs::rename(&tmp, &path).is_err() {
            let _ = std::fs::remove_file(&tmp);
            return None;
        }
    }
    Some(path)
}

/// Python 3, absolute where this machine keeps it, else a PATH lookup. The
/// daemon's systemd `PATH` includes `/usr/bin`, so the bare name also resolves.
#[cfg(not(test))]
fn python3_bin() -> PathBuf {
    let abs = PathBuf::from("/usr/bin/python3");
    if abs.exists() {
        abs
    } else {
        PathBuf::from("python3")
    }
}

// ---- the interactive-session XTEST path (v0.2.17) -------------------------
//
// A background fork is answered through `claude attach`; an ORDINARY
// interactive session cannot be — its terminal's pty belongs to
// gnome-terminal, not to a `bg-pty-host` a client can attach. So its native
// AskUserQuestion selector is driven the way a person at the keyboard would:
// the daemon remembers THAT the session runs in a terminal X window (captured
// on each locally typed prompt — only a switch since v0.2.19) and, on a phone
// tap, finds the session's window by a one-off title written through the
// session's own pts, focuses it and synthesizes the option digit + Return via
// XTEST. Both helpers are embedded python-xlib scripts, materialized to the
// cache dir on use exactly like the focus helper.

/// Reads `_NET_ACTIVE_WINDOW` and prints its id iff it is a terminal.
#[cfg(not(test))]
const CAPTURE_HELPER_PY: &str = include_str!("capture_window.py");
/// Finds the terminal X window showing a title mark, focuses it and types
/// option digits + Return via XTEST.
#[cfg(not(test))]
const XTEST_HELPER_PY: &str = include_str!("xtest_answer.py");

/// Publish an embedded helper to `~/.cache/tinyctb/<filename>` atomically
/// (unique temp + rename, so a concurrent reader never sees a half-written
/// script), rewriting only when the on-disk copy differs. `None` if the cache
/// dir cannot be resolved or written — the caller then does nothing.
#[cfg(not(test))]
fn materialize_named_helper(filename: &str, content: &str) -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CACHE_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))?;
    let dir = base.join("tinyctb");
    std::fs::create_dir_all(&dir).ok()?;
    let path = dir.join(filename);
    let fresh = std::fs::read(&path)
        .map(|c| c == content.as_bytes())
        .unwrap_or(false);
    if !fresh {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let tmp = dir.join(format!("{filename}.{}.{}.tmp", std::process::id(), seq));
        std::fs::write(&tmp, content).ok()?;
        if std::fs::rename(&tmp, &path).is_err() {
            let _ = std::fs::remove_file(&tmp);
            return None;
        }
    }
    Some(path)
}

/// Capture the X window id of the terminal the CURRENT process's session is
/// running in, by reading the active window — valid to call only when local
/// keyboard input is fresh, so the active window is provably this session's
/// terminal. Runs the read-only capture helper; `None` on any failure (no X,
/// no python-xlib, the active window is not a terminal, …), in which case the
/// caller simply does not remember a window and the phone falls back to the
/// held path for this session.
pub(crate) fn capture_active_terminal_window() -> Option<i64> {
    #[cfg(test)]
    return match std::env::var("TINYCTB_TEST_CAPTURE_WINDOW").ok().as_deref() {
        Some("none") | None => None,
        Some(v) => v.parse::<i64>().ok(),
    };
    #[cfg(not(test))]
    {
        let helper = materialize_named_helper("capture_window.py", CAPTURE_HELPER_PY)?;
        let mut cmd = Command::new(python3_bin());
        cmd.arg(&helper).stdin(Stdio::null()).stderr(Stdio::null());
        fill_x_env(&mut cmd);
        let output = cmd.output().ok()?;
        if !output.status.success() {
            return None;
        }
        String::from_utf8_lossy(&output.stdout)
            .trim()
            .parse::<i64>()
            .ok()
    }
}

/// The DB-side gates the XTEST injector consults between its steps. The row —
/// not the screen — is the only identity a terminal we do not own can give us,
/// so it is re-read before every step that matters.
pub(crate) struct XtestGates<'a> {
    /// Is this question still the session's OPEN, untouched row?
    pub(crate) still_open: &'a dyn Fn() -> bool,
    /// Atomically claim the delivery (stamp `delivered_at`) BEFORE the first
    /// key. `false` = another tap already claimed it, or the write failed — in
    /// both cases NOTHING is typed. Stamping first is what makes "keys were
    /// sent but the row still reads open" impossible: no later DB failure can
    /// re-offer a button that would type a second time.
    pub(crate) claim: &'a dyn Fn() -> bool,
    /// After the claim: is the row still unanswered (not settled by the
    /// keyboard / the hook)? Checked right before the Return.
    pub(crate) still_ours: &'a dyn Fn() -> bool,
    /// Undo the claim — called only when NO key was sent, so the button may be
    /// retried. Best-effort; a failed release leaves the row claimed (safe
    /// side: nothing types again, the keyboard still answers).
    pub(crate) release: &'a dyn Fn(),
}

/// How one helper step ended. `TimedOut` is NOT "nothing happened": the helper
/// was killed at its deadline (a wedged X server can park Xlib forever), so
/// for a key step it may or may not have typed — the caller must treat it as
/// typed (never retry, never follow with Return).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StepResult {
    Done,
    /// The helper exited non-zero (not 7): by its contract it sent no key.
    Refused,
    /// Exit 7: a key MAY have gone out but the sequence did not complete
    /// cleanly — treat as typed, never retry, never follow with Return.
    Partial,
    TimedOut,
}

/// Hard wall-clock budget per helper step, spawn to exit: the helper's own
/// waits (find ≤1.5s, focus ≤3s) plus python start-up and slack.
#[cfg(not(test))]
fn step_budget(args: &[&str]) -> Duration {
    match args.first().copied().unwrap_or("") {
        "find" => Duration::from_secs(4),
        "focus" => Duration::from_secs(6),
        _ => Duration::from_secs(3),
    }
}

/// Run one helper step under [`step_budget`]: poll the child, kill + reap it
/// at the deadline. Returns the result and the step's stdout (only `find`
/// prints — a window id, far below any pipe buffer, so reading after exit
/// cannot deadlock).
#[cfg(not(test))]
fn run_helper_bounded(args: &[&str]) -> (StepResult, String) {
    use std::io::Read as _;
    let Some(helper) = materialize_named_helper("xtest_answer.py", XTEST_HELPER_PY) else {
        return (StepResult::Refused, String::new());
    };
    let mut cmd = Command::new(python3_bin());
    cmd.arg(&helper)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    fill_x_env(&mut cmd);
    let Ok(mut child) = cmd.spawn() else {
        return (StepResult::Refused, String::new());
    };
    let deadline = std::time::Instant::now() + step_budget(args);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20));
            }
            _ => break None,
        }
    };
    let Some(status) = status else {
        kill_and_reap(child);
        return (StepResult::TimedOut, String::new());
    };
    let mut out = String::new();
    if let Some(mut stdout) = child.stdout.take() {
        let _ = stdout.read_to_string(&mut out);
    }
    let result = match status.code() {
        Some(0) => StepResult::Done,
        Some(7) => StepResult::Partial,
        _ => StepResult::Refused,
    };
    (result, out)
}

/// SIGKILL a helper and reap it without ever blocking the caller: a child in
/// uninterruptible sleep (a wedged X socket) can outlive SIGKILL for a while,
/// and a plain `wait()` would park the daemon on it. Reaped within a short
/// grace if possible, otherwise by a detached reaper thread.
#[cfg(not(test))]
fn kill_and_reap(mut child: std::process::Child) {
    let _ = child.kill();
    let grace = std::time::Instant::now() + Duration::from_millis(500);
    while std::time::Instant::now() < grace {
        if !matches!(child.try_wait(), Ok(None)) {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    std::thread::spawn(move || {
        let _ = child.wait();
    });
}

/// One step of the XTEST helper (`focus` / `digits` / `enter`), bounded.
#[cfg(not(test))]
fn run_xtest_step(args: &[&str]) -> StepResult {
    run_helper_bounded(args).0
}

#[cfg(test)]
thread_local! {
    /// The helper steps a test run "executed", in order.
    pub(crate) static XTEST_STEPS: std::cell::RefCell<Vec<String>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Test stub: records each step that is `Done`. `TINYCTB_TEST_XTEST` names a
/// step that is REFUSED (`push` / `set` / `find` / `focus` / `digits` /
/// `enter` / `pop`), or `<step>-timeout` / `<step>-partial` for one that
/// times out / reports a partial sequence; `delivered` lets every step
/// through, unset / `unreachable` refuses every step.
#[cfg(test)]
fn run_xtest_step(args: &[&str]) -> StepResult {
    let step = args.first().copied().unwrap_or_default();
    let mode = std::env::var("TINYCTB_TEST_XTEST").unwrap_or_default();
    let result = match mode.as_str() {
        "delivered" => StepResult::Done,
        "" | "unreachable" => StepResult::Refused,
        timed if timed.strip_suffix("-timeout") == Some(step) => StepResult::TimedOut,
        partial if partial.strip_suffix("-partial") == Some(step) => StepResult::Partial,
        other if other.ends_with("-timeout") || other.ends_with("-partial") => StepResult::Done,
        failing if failing == step => StepResult::Refused,
        _ => StepResult::Done,
    };
    if result == StepResult::Done {
        XTEST_STEPS.with(|s| s.borrow_mut().push(args.join(" ")));
    }
    result
}

/// Type option `index` into an interactive session's native selector by
/// XTEST-ing its 1-based digit, then Return, into that session's terminal X
/// window. XTEST types into whatever holds the keyboard focus and we cannot
/// see the terminal's screen, so every step is fenced — by the row, by the
/// session's process, and by a TITLE MARK proving which window is the
/// session's:
///
/// `still_open` → open the session's pts (proven to be held by the same
/// process incarnation) → push its title → set a one-off title → find (the
/// ONE terminal window showing that title) → focus → `still_open` → session
/// still on that pts → `claim` → digits → beat → `still_ours` + session still
/// on that pts → Return → pop.
///
/// The mark is written through the asking session's OWN pts, so the window
/// that shows it is the session's window with the session's tab in front —
/// nothing remembered from the desktop decides where keys go (v0.2.19: a
/// remembered window captured from the globally active one was another
/// session's terminal, and a phone tap typed "1⏎" into it). Every key step
/// re-checks that the window is active AND still shows the mark. The title is
/// popped through the same open pts on every path once the push went out.
///
/// A revocation before the claim types NOTHING (`Unreachable`, retryable). A
/// refused digits step sent no key: the claim is released, `Unreachable`. Once
/// a digit may be out — sent, or its step timed out — the outcome is
/// `Delivered` whatever follows: if the keyboard answered during the beat
/// (`still_ours` false), the session left its pts, or the digit step timed
/// out, the Return is simply withheld. The PostToolUse hook records the
/// session's own result authoritatively, whichever surface won. Never
/// `SubmitPending`: single-select, no Submit tab.
pub(crate) fn inject_option_via_xtest(
    thread_id: &str,
    terminal: &crate::claude::SessionTerminal,
    index: usize,
    gates: &XtestGates,
) -> InjectOutcome {
    let short = thread_id.get(..8).unwrap_or(thread_id);
    if !(gates.still_open)() {
        return InjectOutcome::Unreachable;
    }
    let Some(pts) = SessionPts::open(terminal) else {
        ilog(format!(
            "xtest {short}: session process left its pts -> Unreachable"
        ));
        return InjectOutcome::Unreachable;
    };
    let Some(mark) = TitleMark::set(&pts) else {
        ilog(format!(
            "xtest {short}: title mark not written -> Unreachable"
        ));
        return InjectOutcome::Unreachable;
    };
    let Some(window) = run_xtest_find(&mark.text) else {
        ilog(format!(
            "xtest {short}: no single terminal window shows the mark -> Unreachable"
        ));
        return InjectOutcome::Unreachable;
    };
    let window = window.to_string();
    if run_xtest_step(&["focus", &window, &mark.text]) != StepResult::Done {
        ilog(format!(
            "xtest {short}: window {window} not focused -> Unreachable"
        ));
        return InjectOutcome::Unreachable;
    }
    // The focus wait is the long step: re-read the row, and the session's
    // hold on its pts, after it.
    if !(gates.still_open)() {
        return InjectOutcome::Unreachable;
    }
    if !pts.still_session() {
        ilog(format!(
            "xtest {short}: session process left its pts -> Unreachable"
        ));
        return InjectOutcome::Unreachable;
    }
    // Claim BEFORE the first key; lose the claim → type nothing.
    if !(gates.claim)() {
        return InjectOutcome::Unreachable;
    }
    let digits = (index + 1).to_string();
    match run_xtest_step(&["digits", &window, &mark.text, &digits]) {
        StepResult::Done => {}
        StepResult::Refused => {
            // By contract NO key was sent (window not active / mark gone / …).
            (gates.release)();
            ilog(format!(
                "xtest {short}: window {window} lost focus or mark, no key -> Unreachable"
            ));
            return InjectOutcome::Unreachable;
        }
        incomplete @ (StepResult::Partial | StepResult::TimedOut) => {
            // A digit may be out. Never retry (it could type twice) and never
            // submit an answer we cannot vouch for. A KILLED step may have
            // left the key down: release it (bounded, best-effort).
            if incomplete == StepResult::TimedOut {
                let _ = run_xtest_step(&["release", &digits]);
            }
            ilog(format!(
                "xtest {short}: window {window} digit step incomplete ({incomplete:?}), return withheld -> Delivered"
            ));
            return InjectOutcome::Delivered;
        }
    }
    // A person keys "3 ⏎" with a beat; the selector needs it too.
    std::thread::sleep(XTEST_KEY_GAP);
    // The Return is the key that submits — only while the row is still ours
    // and the session still sits on the pts that showed the mark.
    let entered = (gates.still_ours)()
        && pts.still_session()
        && match run_xtest_step(&["enter", &window, &mark.text]) {
            StepResult::Done => true,
            StepResult::TimedOut => {
                let _ = run_xtest_step(&["release", &digits]);
                false
            }
            StepResult::Refused | StepResult::Partial => false,
        };
    ilog(format!(
        "xtest {short}: window {window} typed, return {} -> Delivered",
        if entered { "sent" } else { "withheld" }
    ));
    InjectOutcome::Delivered
}

/// The key tokens of an interactive batch's ONE typing pass (v0.2.20):
/// `←`×total resets to the first tab (the bar clamps there — measured, no
/// wrap), then per tab either its option digit (selects it AND moves on) or
/// `→` (skip — a tab the phone left unanswered, or the keyboard answered, is
/// left exactly as it is), then one more `→`, which clamps on Submit. The
/// Return that submits is NOT part of it: it is sent only after the row
/// re-checks. `picks[seq]` = the 0-based option for tab `seq`.
pub(crate) fn batch_key_tokens(total: usize, picks: &[TabPick]) -> Option<Vec<String>> {
    let mut tokens = vec!["L".to_string(); total];
    for seq in 0..total {
        match picks.get(seq).unwrap_or(&TabPick::Skip) {
            // A single digit per tab: a second digit would land on the NEXT tab.
            TabPick::Single(index) if *index < 9 => tokens.push((index + 1).to_string()),
            TabPick::Single(_) => return None,
            // A multi-select tab: each digit toggles one box and the dialog
            // stays on the tab, so `→` moves on afterwards. Nothing checked
            // reads as skipped.
            TabPick::Multi(indexes) => {
                if indexes.iter().any(|i| *i >= 9) {
                    return None;
                }
                tokens.extend(indexes.iter().map(|i| (i + 1).to_string()));
                tokens.push("R".to_string());
            }
            TabPick::Skip => tokens.push("R".to_string()),
        }
    }
    tokens.push("R".to_string());
    Some(tokens)
}

/// What the phone chose for one tab of an interactive batch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TabPick {
    /// Not answered from the phone: `→` over it, leaving it as it is.
    Skip,
    /// A single-select tab's option.
    Single(usize),
    /// A multi-select tab's checked options (each toggled once from clear).
    Multi(Vec<usize>),
}

/// Type an INTERACTIVE session's whole multi-question batch in one pass
/// (v0.2.20) and submit it. The terminal's screen cannot be read, so tabs are
/// not typed one by one as they are answered: the phone's answers are staged,
/// and when every tab is staged (or「提交已答的」is tapped) this navigates and
/// types them all — see [`batch_key_tokens`] — then presses Return on the
/// Submit tab, whose default item submits (unanswered tabs included).
///
/// Same fences as [`inject_option_via_xtest`]: the session's own pts, a title
/// mark, focus, the rows re-read, then the batch CLAIM (every row at once)
/// before the first key; the helper re-checks focus and mark before EVERY key.
/// A refused keys step sent nothing (claim released, `Unreachable`); an
/// incomplete one may have typed (`Delivered`, Return withheld — the keyboard
/// finishes, the PostToolUse hook records what was really submitted).
pub(crate) fn inject_batch_via_xtest(
    thread_id: &str,
    terminal: &crate::claude::SessionTerminal,
    total: usize,
    picks: &[TabPick],
    gates: &XtestGates,
    on_pc_key: &dyn Fn(),
) -> InjectOutcome {
    let short = thread_id.get(..8).unwrap_or(thread_id);
    let Some(tokens) = batch_key_tokens(total, picks) else {
        return InjectOutcome::Unreachable;
    };
    let tokens = tokens.join(",");
    if !(gates.still_open)() {
        return InjectOutcome::Unreachable;
    }
    let Some(pts) = SessionPts::open(terminal) else {
        ilog(format!(
            "xtest-batch {short}: session process left its pts -> Unreachable"
        ));
        return InjectOutcome::Unreachable;
    };
    let Some(mark) = TitleMark::set(&pts) else {
        ilog(format!(
            "xtest-batch {short}: title mark not written -> Unreachable"
        ));
        return InjectOutcome::Unreachable;
    };
    let Some(window) = run_xtest_find(&mark.text) else {
        ilog(format!(
            "xtest-batch {short}: no single terminal window shows the mark -> Unreachable"
        ));
        return InjectOutcome::Unreachable;
    };
    let window = window.to_string();
    if run_xtest_step(&["focus", &window, &mark.text]) != StepResult::Done {
        ilog(format!(
            "xtest-batch {short}: window {window} not focused -> Unreachable"
        ));
        return InjectOutcome::Unreachable;
    }
    // ONE helper process for the whole pass, its physical-key fence up from
    // before the claim to after the Return (Astra r2): the claim happens only
    // once the helper says `ready` (listening), and the Return only after the
    // rows re-check while it is still listening.
    let claimed = std::cell::Cell::new(false);
    let on_ready = || {
        if !(gates.still_open)() || !pts.still_session() {
            return false;
        }
        let won = (gates.claim)();
        claimed.set(won);
        won
    };
    // A failed re-check — settled at the PC, OR an unreadable row — withholds
    // the Return; the caller tells the two apart from the rows (Sol r6: a DB
    // error must never read as "submitted at the PC").
    let on_typed = || (gates.still_ours)() && pts.still_session();
    let result = run_batch_pass(&window, &mark.text, &tokens, &on_ready, &on_typed);
    let outcome = match result {
        // Nothing typed: give the claim back (if taken) so a retry may type.
        BatchPass::NothingTyped => {
            if claimed.get() {
                (gates.release)();
            }
            InjectOutcome::Unreachable
        }
        BatchPass::Entered => InjectOutcome::Delivered,
        // A PHYSICAL key during the pass — the PC answering (电脑优先): the
        // caller records it. Nothing typed → the claim goes back first.
        BatchPass::PcKey { typed: false } | BatchPass::NoFence => {
            if claimed.get() {
                (gates.release)();
            }
            on_pc_key();
            InjectOutcome::Unreachable
        }
        BatchPass::PcKey { typed: true } => {
            on_pc_key();
            InjectOutcome::SubmitPending
        }
        // Typed but WE withheld the Return (settled, or the session left
        // its pts): never retyped, never claimed as submitted.
        BatchPass::TypedNoEnter => InjectOutcome::SubmitPending,
    };
    ilog(format!(
        "xtest-batch {short}: window {window} tokens {tokens}: {result:?} -> {outcome:?}"
    ));
    outcome
}

/// A live physical-key fence (v0.2.20, the user's 电脑优先 rule): the
/// helper's `watch` mode, subscribed to XInput2 raw key presses. While it
/// runs, any key pressed at the PC — the keyboard answering the dialog
/// itself — makes [`KeyWatch::pressed`] true for good. An unanswered or
/// failed check reads as pressed (never claim a silence we did not see).
pub(crate) struct KeyWatch {
    #[cfg(not(test))]
    child: Option<std::process::Child>,
    #[cfg(not(test))]
    stdin: Option<std::process::ChildStdin>,
    #[cfg(not(test))]
    rx: std::sync::mpsc::Receiver<String>,
    #[cfg(test)]
    checks: std::cell::Cell<u32>,
    seen: std::cell::Cell<bool>,
}

impl KeyWatch {
    /// Start watching; `None` if the fence cannot be put up (no X, no
    /// XInput2, the helper did not say `ready` in time).
    #[cfg(not(test))]
    pub(crate) fn start() -> Option<Self> {
        use std::io::BufRead as _;
        let helper = materialize_named_helper("xtest_answer.py", XTEST_HELPER_PY)?;
        let mut cmd = Command::new(python3_bin());
        cmd.arg(&helper)
            .args(["watch", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        fill_x_env(&mut cmd);
        let mut child = cmd.spawn().ok()?;
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            kill_and_reap(child);
            return None;
        };
        let (tx, rx) = std::sync::mpsc::channel::<String>();
        std::thread::spawn(move || {
            for line in std::io::BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if tx.send(line.trim().to_string()).is_err() {
                    break;
                }
            }
        });
        let watch = Self {
            child: Some(child),
            stdin: Some(stdin),
            rx,
            seen: std::cell::Cell::new(false),
        };
        match watch.rx.recv_timeout(Duration::from_secs(4)) {
            Ok(line) if line == "ready" => Some(watch),
            _ => None,
        }
    }

    /// Has a physical key been pressed since [`KeyWatch::start`]? Sticky.
    #[cfg(not(test))]
    pub(crate) fn pressed(&self) -> bool {
        use std::io::Write as _;
        if self.seen.get() {
            return true;
        }
        // `stdin` is only written from this thread; the Option dance keeps
        // `&self` (the callers hold it in `Fn` closures).
        let ok = self
            .stdin
            .as_ref()
            .map(|mut stdin| {
                stdin
                    .write_all(b"check\n")
                    .and_then(|_| stdin.flush())
                    .is_ok()
            })
            .unwrap_or(false);
        let clean = ok
            && matches!(self.rx.recv_timeout(Duration::from_secs(1)), Ok(line) if line == "clean");
        if !clean {
            self.seen.set(true);
        }
        !clean
    }

    /// Test stub: `TINYCTB_TEST_KEYWATCH` = `none` (cannot start), `pressed`
    /// (pressed from the first check), `late` (from the second check on);
    /// anything else = clean.
    #[cfg(test)]
    pub(crate) fn start() -> Option<Self> {
        (std::env::var("TINYCTB_TEST_KEYWATCH").as_deref() != Ok("none")).then(|| Self {
            checks: std::cell::Cell::new(0),
            seen: std::cell::Cell::new(false),
        })
    }

    #[cfg(test)]
    pub(crate) fn pressed(&self) -> bool {
        self.checks.set(self.checks.get() + 1);
        let pressed = match std::env::var("TINYCTB_TEST_KEYWATCH").as_deref() {
            Ok("pressed") => true,
            Ok("late") => self.checks.get() >= 2,
            _ => false,
        };
        self.seen.set(self.seen.get() || pressed);
        self.seen.get()
    }
}

#[cfg(not(test))]
impl Drop for KeyWatch {
    fn drop(&mut self) {
        drop(self.stdin.take());
        if let Some(child) = self.child.take() {
            kill_and_reap(child);
        }
    }
}

thread_local! {
    /// Set when a multi-question dialog's batch Enter was written (see
    /// [`take_enter_sent`]).
    static ENTER_SENT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether the batch Enter was written since the last call (and reset). A
/// caller brackets an injection with it: after the Enter the phone's answer
/// is submitted, and a later PC key does not take the batch (Sol r9).
pub(crate) fn take_enter_sent() -> bool {
    ENTER_SENT.with(|sent| sent.replace(false))
}

/// Test seam: pretend an injection pressed the batch Enter.
#[cfg(test)]
pub(crate) fn note_enter_sent() {
    ENTER_SENT.with(|sent| sent.set(true));
}

/// How long a batch helper may take from `go` to `typed`, sized by its key
/// count: each key is ~0.3s in the helper (press, release, the 0.25s beat,
/// the per-key checks) plus slack. 4 tabs × 8 ticks is ~41 keys (Astra r1).
fn batch_typing_budget(keys: usize) -> Duration {
    Duration::from_millis(2_000 + keys as u64 * 450)
}

/// How a `batch` helper pass ended (see `xtest_answer.py batch`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BatchPass {
    /// No key was typed (refused before / at `go`, or stopped before the
    /// first key).
    NothingTyped,
    /// Every key typed, then WE withheld the Return (exit 11).
    TypedNoEnter,
    /// Every key typed and the Return sent.
    Entered,
    /// A physical key seen (exit 13 / 14 / 15) — or the pass ended any other
    /// way once `go` was sent (timeout, error, focus / mark lost), where the
    /// fence's verdict is unknown: the PC's under 电脑优先. `typed` = keys
    /// may already be in.
    PcKey { typed: bool },
    /// The helper could not put its physical-key fence up (exit 1 before
    /// `ready`); nothing typed, no claim taken.
    NoFence,
}

/// Drive one `batch` helper: wait for `ready` (its fence is listening), ask
/// `on_ready` (re-check + claim) before `go`, wait for `typed`, ask
/// `on_typed` (re-check) before `enter`. Every wait is bounded; a helper
/// that misses a deadline is killed.
#[cfg(not(test))]
fn run_batch_pass(
    window: &str,
    mark: &str,
    tokens: &str,
    on_ready: &dyn Fn() -> bool,
    on_typed: &dyn Fn() -> bool,
) -> BatchPass {
    use std::io::{BufRead as _, Write as _};
    let Some(helper) = materialize_named_helper("xtest_answer.py", XTEST_HELPER_PY) else {
        return BatchPass::NothingTyped;
    };
    let mut cmd = Command::new(python3_bin());
    cmd.arg(&helper)
        .args(["batch", window, mark, tokens])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    fill_x_env(&mut cmd);
    let Ok(mut child) = cmd.spawn() else {
        return BatchPass::NothingTyped;
    };
    let (Some(mut stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
        kill_and_reap(child);
        return BatchPass::NothingTyped;
    };
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    std::thread::spawn(move || {
        for line in std::io::BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            if tx.send(line.trim().to_string()).is_err() {
                break;
            }
        }
    });
    // `Some(true)`: the word arrived; `Some(false)`: the helper exited (or
    // closed stdout) first; `None`: the deadline passed.
    let wait_for = |word: &str, budget: Duration| -> Option<bool> {
        let deadline = std::time::Instant::now() + budget;
        loop {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                return None;
            }
            match rx.recv_timeout(left) {
                Ok(line) if line == word => return Some(true),
                Ok(_) => continue,
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return Some(false),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => return None,
            }
        }
    };
    let exit_code = |child: &mut std::process::Child| -> Option<i32> {
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        loop {
            match child.try_wait() {
                Ok(Some(status)) => return status.code(),
                Ok(None) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                _ => return None,
            }
        }
    };
    match wait_for("ready", Duration::from_secs(4)) {
        Some(true) => {}
        Some(false) => {
            // Exit 1 before `ready`: the physical-key fence could not be put
            // up (no XInput2 / X) — the PC keyboard cannot be ruled out, so
            // under 电脑优先 the PC has it (Sol r8). Other refusals (window,
            // focus, mark) type nothing and may be retried.
            return match exit_code(&mut child) {
                Some(1) => BatchPass::NoFence,
                _ => BatchPass::NothingTyped,
            };
        }
        None => {
            // Stuck before `ready` (e.g. wedged in an X round-trip): its
            // fence never came up — the PC cannot be ruled out (Sol r9).
            kill_and_reap(child);
            return BatchPass::NoFence;
        }
    }
    if !on_ready() {
        let _ = stdin.write_all(b"abort\n");
        drop(stdin);
        if exit_code(&mut child).is_none() {
            kill_and_reap(child);
        }
        return BatchPass::NothingTyped;
    }
    if stdin
        .write_all(b"go\n")
        .and_then(|_| stdin.flush())
        .is_err()
    {
        kill_and_reap(child);
        return BatchPass::NothingTyped;
    }
    match wait_for("typed", batch_typing_budget(tokens.split(',').count())) {
        Some(true) => {}
        Some(false) => {
            // Once `go` was sent, any end that is not a clean refusal leaves
            // the fence's verdict unknown for keys that may be in — under
            // 电脑优先 that is the PC's (Sol r9): a timeout, an error, focus
            // or mark lost mid-pass.
            return match exit_code(&mut child) {
                Some(13) => BatchPass::PcKey { typed: false },
                Some(4) | Some(6) | Some(3) | Some(1) | Some(2) => BatchPass::NothingTyped,
                Some(_) => BatchPass::PcKey { typed: true },
                None => {
                    kill_and_reap(child);
                    let _ = run_xtest_step(&["release", "123456789"]);
                    BatchPass::PcKey { typed: true }
                }
            };
        }
        None => {
            kill_and_reap(child);
            let _ = run_xtest_step(&["release", "123456789"]);
            return BatchPass::PcKey { typed: true };
        }
    }
    let word: &[u8] = if on_typed() { b"enter\n" } else { b"abort\n" };
    if stdin.write_all(word).and_then(|_| stdin.flush()).is_err() {
        kill_and_reap(child);
        return BatchPass::TypedNoEnter;
    }
    drop(stdin);
    match exit_code(&mut child) {
        Some(0) => BatchPass::Entered,
        // 11: WE withheld the Return (settled, or the session left its pts).
        Some(11) => BatchPass::TypedNoEnter,
        // 15 a physical key; 12 focus / mark gone; 7 an error around the
        // Return; or no exit at all: not submitted, and the PC cannot be
        // ruled out (Sol r9).
        Some(_) => BatchPass::PcKey { typed: true },
        None => {
            kill_and_reap(child);
            BatchPass::PcKey { typed: true }
        }
    }
}

/// Test stub for [`run_batch_pass`], driven by `TINYCTB_TEST_XTEST` like the
/// other steps: `batch` refuses before `ready`; `batch-stop` stops before the
/// first key (after the claim); `batch-partial` / `batch-timeout` cut the
/// pass short; `enter` refuses the Return. Records `batch <window> <mark>
/// <tokens>` once typed and `enter <window> <mark>` once the Return is sent.
#[cfg(test)]
fn run_batch_pass(
    window: &str,
    mark: &str,
    tokens: &str,
    on_ready: &dyn Fn() -> bool,
    on_typed: &dyn Fn() -> bool,
) -> BatchPass {
    let mode = std::env::var("TINYCTB_TEST_XTEST").unwrap_or_default();
    if mode.is_empty() || mode == "unreachable" || mode == "batch" {
        return BatchPass::NothingTyped;
    }
    if mode == "batch-nofence" {
        return BatchPass::NoFence;
    }
    if !on_ready() {
        return BatchPass::NothingTyped;
    }
    match mode.as_str() {
        "batch-stop" => return BatchPass::NothingTyped,
        "batch-pc" => return BatchPass::PcKey { typed: false },
        "batch-pc-typed" => return BatchPass::PcKey { typed: true },
        "batch-partial" => return BatchPass::PcKey { typed: true },
        "batch-timeout" => {
            let _ = run_xtest_step(&["release", "123456789"]);
            return BatchPass::PcKey { typed: true };
        }
        _ => {}
    }
    XTEST_STEPS.with(|s| {
        s.borrow_mut()
            .push(format!("batch {window} {mark} {tokens}"))
    });
    if !on_typed() {
        return BatchPass::TypedNoEnter;
    }
    if mode == "enter" {
        // The Return refused by the helper (focus / mark gone).
        return BatchPass::PcKey { typed: true };
    }
    XTEST_STEPS.with(|s| s.borrow_mut().push(format!("enter {window} {mark}")));
    BatchPass::Entered
}

/// The asking session's pts, opened ONCE and proven to be held by the same
/// process incarnation that asked. Everything written to the terminal — the
/// title push, the mark, the pop — goes through this one descriptor, so a pts
/// number recycled to another terminal after the session exits can never be
/// reached by path (the held descriptor stays bound to the original tty; once
/// that is hung up, writes merely fail).
struct SessionPts {
    #[cfg_attr(test, allow(dead_code))]
    terminal: crate::claude::SessionTerminal,
    #[cfg(not(test))]
    file: std::fs::File,
}

impl SessionPts {
    /// `None` unless the recorded process is still the same incarnation and
    /// holds, on a standard fd, the very device just opened.
    #[cfg(not(test))]
    fn open(terminal: &crate::claude::SessionTerminal) -> Option<Self> {
        use std::os::unix::fs::OpenOptionsExt as _;
        // Cheap early out before touching the path at all.
        if crate::claude::process_start_ticks(terminal.pid).as_deref()
            != Some(terminal.start.as_str())
        {
            return None;
        }
        let file = std::fs::OpenOptions::new()
            .append(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
            .open(&terminal.tty)
            .ok()?;
        let pts = Self {
            terminal: terminal.clone(),
            file,
        };
        pts.still_session().then_some(pts)
    }

    /// Does the recorded process — the same incarnation, read before AND
    /// after — still hold the device this descriptor is open on? The process
    /// was alive across the whole check and kept that pts on its stdio, so the
    /// pts could not have been freed and recycled in between.
    #[cfg(not(test))]
    fn still_session(&self) -> bool {
        use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _};
        let pid = self.terminal.pid;
        let same_incarnation = || {
            crate::claude::process_start_ticks(pid).as_deref() == Some(self.terminal.start.as_str())
        };
        let Ok(ours) = self.file.metadata() else {
            return false;
        };
        if !ours.file_type().is_char_device() || !same_incarnation() {
            return false;
        }
        let held = [0u32, 1, 2].iter().any(|fd| {
            std::fs::metadata(format!("/proc/{pid}/fd/{fd}"))
                .is_ok_and(|meta| meta.file_type().is_char_device() && meta.rdev() == ours.rdev())
        });
        held && same_incarnation()
    }

    /// Bounded, non-blocking write of the whole of `bytes` (see
    /// `approvals::write_bounded`); `false` if any of it did not go out.
    #[cfg(not(test))]
    fn write(&self, _step: &str, bytes: &[u8]) -> bool {
        crate::approvals::write_all_within(&self.file, bytes, Duration::from_millis(300)).is_ok()
    }

    /// Test stub: `TINYCTB_TEST_SESSION_TERMINAL_NOW` (`pid:start:pts`) is what
    /// `/proc` shows when the pts is opened — default: exactly the recorded
    /// terminal; any difference (a recycled pid, another pts) refuses.
    #[cfg(test)]
    fn open(terminal: &crate::claude::SessionTerminal) -> Option<Self> {
        let now = std::env::var("TINYCTB_TEST_SESSION_TERMINAL_NOW")
            .ok()
            .and_then(|raw| crate::claude::parse_session_terminal(&raw))
            .unwrap_or_else(|| terminal.clone());
        (now == *terminal).then(|| Self {
            terminal: terminal.clone(),
        })
    }

    /// Test stub: `TINYCTB_TEST_SESSION_TERMINAL_LEAVES` = the session left
    /// its pts after the mark went up.
    #[cfg(test)]
    fn still_session(&self) -> bool {
        std::env::var("TINYCTB_TEST_SESSION_TERMINAL_LEAVES").is_err()
    }

    /// Test stub: recorded as a step (`push` / `set` / `pop`).
    #[cfg(test)]
    fn write(&self, step: &str, _bytes: &[u8]) -> bool {
        run_xtest_step(&[step]) == StepResult::Done
    }
}

/// A one-off title shown by the session's terminal while a phone answer is
/// typed: pushed (`CSI 22;2 t`), then set (`OSC 2`), through the session's
/// pts; popped (`CSI 23;2 t`) on drop. The pop is armed the moment the push
/// is out — a failed set still restores. VTE keeps a title stack, so the pop
/// restores the session's own title (verified on gnome-terminal 2026-10-09).
struct TitleMark<'a> {
    pts: &'a SessionPts,
    text: String,
    /// The set may have been cut mid-sequence: the terminal could still be
    /// inside the OSC string and would swallow the pop as title text, so the
    /// pop is preceded by CAN, which aborts any sequence in progress.
    set_incomplete: bool,
}

impl<'a> TitleMark<'a> {
    fn set(pts: &'a SessionPts) -> Option<Self> {
        let text = title_mark_text()?;
        if !pts.write("push", b"\x1b[22;2t") {
            // Possibly cut mid-CSI: abort it so the session's next output is
            // not swallowed as its tail. A complete push would have
            // succeeded, so there is nothing to pop.
            let _ = pts.write("cancel", b"\x18");
            return None;
        }
        let mut mark = Self {
            pts,
            text,
            set_incomplete: true,
        };
        let set = format!("\x1b]2;{}\x07", mark.text);
        // On failure `mark` drops here: CAN, then pop.
        if !pts.write("set", set.as_bytes()) {
            return None;
        }
        mark.set_incomplete = false;
        Some(mark)
    }
}

impl Drop for TitleMark<'_> {
    fn drop(&mut self) {
        let written = if self.set_incomplete {
            self.pts.write("cancel+pop", b"\x18\x1b[23;2t")
        } else {
            self.pts.write("pop", b"\x1b[23;2t")
        };
        if !written {
            ilog("xtest: session title not restored (pop not written)".to_string());
        }
    }
}

/// A fresh, unguessable title — unique per tap, so exactly one window can
/// show it. Fixed in tests so the recorded steps are stable.
fn title_mark_text() -> Option<String> {
    #[cfg(test)]
    return Some("tinyctb-mark".to_string());
    #[cfg(not(test))]
    crate::claude::generate_session_uuid().ok().map(|id| {
        format!(
            "tinyctb-{}",
            id.replace('-', "").get(..16).unwrap_or_default()
        )
    })
}

/// The X window showing `mark` as its title, via the helper's bounded `find`
/// step; `None` if none (or more than one) does, or the step timed out.
#[cfg(not(test))]
fn run_xtest_find(mark: &str) -> Option<i64> {
    match run_helper_bounded(&["find", mark]) {
        (StepResult::Done, out) => out.trim().parse::<i64>().ok(),
        _ => None,
    }
}

/// Test stub: the marked window is always 0x2a526d7 unless `find` fails.
#[cfg(test)]
fn run_xtest_find(mark: &str) -> Option<i64> {
    (run_xtest_step(&["find", mark]) == StepResult::Done).then_some(0x2a526d7)
}

/// The beat between the option digit and Return (zero in tests).
#[cfg(not(test))]
const XTEST_KEY_GAP: Duration = Duration::from_millis(250);
#[cfg(test)]
const XTEST_KEY_GAP: Duration = Duration::from_millis(0);

/// Open the fork's native dialog in a desktop window. The window closes when
/// `claude attach` exits (when the viewer detaches or the session ends).
/// Fire-and-forget: a failure to pop the window is not fatal — the phone
/// remains the other surface.
pub(crate) fn pop_attach_window(session_id: &str) -> Result<()> {
    // The window runs the SAME claude the daemon resolves (CLAUDE_BIN / a
    // wrapper), never a bare PATH lookup. An invalid CLAUDE_BIN is an ERROR, not
    // a fallback — better no window than one driving the wrong binary; the
    // caller logs it and the phone remains the other surface.
    let claude_bin = crate::claude::resolve_claude_binary()
        .context("resolve claude for attach window")?
        .path
        .to_string_lossy()
        .into_owned();
    let terminal = terminal_bin();
    let argv = attach_window_argv(session_id, &claude_bin);

    // Preferred (production): launch THROUGH the python-xlib focus helper so the
    // popped window comes to the foreground with keyboard focus. Mutter denies
    // focus to a window a background daemon maps (the "dialog flashed but has no
    // focus" report), and the helper steals it back with `_NET_ACTIVE_WINDOW`
    // source=2. The helper always spawns the terminal itself — even if X or
    // python-xlib is unavailable — so the window never depends on focus working;
    // only if `python3` cannot be launched AT ALL do we fall through to popping
    // the terminal directly.
    #[cfg(not(test))]
    if let Some(helper) = materialize_focus_helper() {
        let mut cmd = Command::new(python3_bin());
        cmd.arg(&helper)
            .arg(&terminal)
            .args(&argv)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        fill_x_env(&mut cmd);
        if cmd.spawn().is_ok() {
            return Ok(());
        }
    }

    let mut cmd = Command::new(&terminal);
    cmd.args(&argv)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    fill_x_env(&mut cmd);
    cmd.spawn()
        .with_context(|| format!("pop attach window for {session_id}"))?;
    Ok(())
}

/// True when `argv` is exactly a `<claude> attach <short>` client — the popped
/// viewer window's process, and NOT the fork itself. The fork runs under
/// `bg-pty-host` with a long, totally different argv, so this narrow 3-element
/// shape can only ever match an attach client.
///
/// `argv[0]` matches either the EXACT claude path the pop resolved
/// (`claude_path` — the native/symlink case, where `execve` preserves argv[0]),
/// OR any argv[0] whose BASENAME is exactly `claude` — the real binary an
/// `exec`-type wrapper lands on. That covers both `exec /real/claude "$@"`
/// (argv[0] = `/real/claude`) and the common PATH form `exec claude "$@"`
/// (argv[0] = a bare `claude`, no slash). Requiring the whole basename to equal
/// `claude` keeps it precise: it excludes a stray `/tmp/notclaude` (basename
/// `notclaude`) and a bare `notclaude` — the false positive a loose
/// `ends_with("claude")` had (Sol review, rounds 1–3). It DOES also match this
/// same fork's own headless injector (`with_attach_pty`, another
/// `<claude> attach <short>`), which is harmless: by the time the answer is
/// recorded that injector has delivered, and SIGTERMing it just ends an already
/// finished pty. Residual, unclosable, documented as a known limit — stated
/// generally so it is complete by construction: ANY wrapper whose RUNNING
/// argv[0] is neither `claude_path` nor has basename `claude` won't be matched
/// (a leak, never a mis-kill). That covers an `exec` to a renamed / versioned /
/// `readlink`-resolved real binary (`claude.real`), a shebang wrapper with NO
/// `exec` (the kernel prepends the interpreter, so argv is not 3 elements), and
/// `exec -a <name>` that rewrites argv[0]. The common forms — native, symlink,
/// `exec /real/claude`, bare `exec claude` — are all covered.
fn is_attach_client_argv(argv: &[&[u8]], claude_path: &[u8], short: &str) -> bool {
    if argv.len() != 3 || argv[1] != b"attach" || argv[2] != short.as_bytes() {
        return false;
    }
    // basename(argv[0]) = the segment after the last '/', or the whole arg when
    // there is none (a bare `claude`). rsplit always yields at least one item.
    let basename = argv[0].rsplit(|b| *b == b'/').next().unwrap_or(argv[0]);
    argv[0] == claude_path || basename == b"claude"
}

/// True when this process's `/proc/<pid>/environ` carries the daemon's pop
/// marker — the environ is NUL-separated `KEY=VALUE` entries, and `env
/// <POPPED_MARKER> …` put an exact `TINYCTB_ATTACH_POPPED=1` entry there. Pure
/// over the raw environ bytes so it is testable without `/proc`.
fn environ_has_marker(environ: &[u8], marker: &[u8]) -> bool {
    environ.split(|b| *b == 0).any(|entry| entry == marker)
}

/// Close any popped `claude attach <short-id>` viewer window for this fork — the
/// window the DAEMON popped so a person could answer the ONE question is done
/// the moment the question settles, so it should not linger showing the fork's
/// ongoing output. Scans `/proc` for the attach CLIENT process (matched by its
/// exact argv via [`is_attach_client_argv`], never the fork) AND carrying the
/// [`POPPED_MARKER`] in its environ, then SIGTERMs it; `gnome-terminal` closes
/// the window as its child exits. The marker is the crucial guard: a
/// `claude attach <short>` the USER opened to watch the session has NO marker
/// and is left completely alone — never yanked out from under someone who
/// answered in it at the keyboard (0.2.14 fix). Best-effort: a missing `/proc`,
/// an unreadable cmdline/environ, or a failed kill is not fatal.
pub(crate) fn close_attach_windows(session_id: &str) {
    let short = short_id(session_id);
    // Match argv[0] against the SAME claude the pop resolved, so a `cc` /
    // `claude-wrapper` symlink is still closed and a stray `/tmp/notclaude`
    // isn't. If claude can't be resolved right now, skip closing — best-effort,
    // exactly like a failed pop (the window then lingers, never mis-kills).
    let Ok(resolved) = crate::claude::resolve_claude_binary() else {
        return;
    };
    let claude_path = resolved.path.to_string_lossy();
    let claude_path = claude_path.as_bytes();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid) = name.to_str().and_then(|s| s.parse::<i32>().ok()) else {
            continue;
        };
        let Ok(raw) = std::fs::read(format!("/proc/{pid}/cmdline")) else {
            continue;
        };
        // /proc/<pid>/cmdline is NUL-separated with a trailing NUL; drop ONLY
        // that trailing empty, keeping any (rare) internal empty arg so the
        // "exactly three args" shape stays strict (Sol review).
        let mut argv: Vec<&[u8]> = raw.split(|b| *b == 0).collect();
        if argv.last().is_some_and(|s| s.is_empty()) {
            argv.pop();
        }
        if !is_attach_client_argv(&argv, claude_path, &short) {
            continue;
        }
        // Only a window the DAEMON popped (carrying POPPED_MARKER in its environ)
        // is closed — NEVER a `claude attach <short>` the user opened themselves,
        // which has no marker. An unreadable environ means we can't prove it was
        // ours, so we leave it alone (fail safe: don't kill a maybe-user window).
        let Ok(environ) = std::fs::read(format!("/proc/{pid}/environ")) else {
            continue;
        };
        if !environ_has_marker(&environ, POPPED_MARKER.as_bytes()) {
            continue;
        }
        // SIGTERM the viewer; the fork (a different process tree) is untouched.
        unsafe {
            libc::kill(pid, libc::SIGTERM);
        }
    }
}

// ---- the headless phone-side injection ------------------------------------

/// How long to WAIT for `claude attach` to connect and the fork's dialog to
/// render before giving up, and how long to read the fork's next state after
/// the Enter. The connect budget is a CEILING, not a fixed sleep — the presence
/// check returns the instant the dialog's chrome appears (see `wait_for_chrome`),
/// so a generous ceiling only bounds a dialog that never shows. It is generous
/// because the real `claude attach` can take a second or more to paint (proven
/// on-machine 2026-09-03: the chrome surfaced ~2s after connect), and a check
/// that raced that render was the 0.2.11 phone-inject failure.
const ATTACH_CONNECT_WAIT: Duration = Duration::from_secs(8);
const ATTACH_SETTLE_WAIT: Duration = Duration::from_secs(3);

/// The selector's own footer hint, drawn ONLY while an AskUserQuestion dialog
/// is live (`Enter to select · ↑/↓ to navigate · Esc to cancel`) — once
/// answered the dialog collapses to `User answered Claude's questions: …`, so
/// this line is gone, which is what makes it a reliable "the dialog is still
/// up" signature (unlike the option labels, which echo into scrollback). It is
/// English and fixed, regardless of the question's own language. VERIFIED live
/// on a real `claude attach` dialog 2026-09-03 — the earlier `Select with
/// numbers` guess (read from a different, non-interactive selector component)
/// never matched the interactive dialog.
///
/// Matched without its first letter: Claude Code 2.1.346 lower-cased the
/// hint line (`enter to select`, measured 2026-12-13; 2.1.340 still wrote
/// `Enter to select`), and a fork on either version must be answerable.
const SELECTOR_CHROME: &[u8] = b"nter to select";

/// A person keys "3 ⏎" with a beat between the digit and Enter; leave the
/// same beat so the selector's input buffer holds the digit before Enter
/// reads it — Enter on an empty buffer would submit the DEFAULTS.
const SELECTOR_KEY_GAP: Duration = Duration::from_millis(200);

/// The default (connect, settle) waits — overridable in tests so a stub
/// attach need not burn the real seconds (up to an 8s connect ceiling plus a
/// 3s settle). The connect value is a CEILING: `wait_for_chrome` returns the
/// instant the dialog appears, so a live dialog costs only its render time.
fn default_waits() -> (Duration, Duration) {
    #[cfg(test)]
    if let Ok(ms) = std::env::var("TINYCTB_TEST_ATTACH_WAIT_MS") {
        let d = Duration::from_millis(ms.parse().unwrap_or(600));
        return (d, d);
    }
    (ATTACH_CONNECT_WAIT, ATTACH_SETTLE_WAIT)
}

/// What an injection attempt did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InjectOutcome {
    /// The keystrokes were put in front of a LIVE dialog: the selector chrome was
    /// present, and the option number + Enter were written to it. This does NOT
    /// claim the fork RECORDED them — the PostToolUse "answered" hook records the
    /// fork's OWN result authoritatively when the turn completes (whichever
    /// surface won the "谁先抢答" race, and exactly what it chose). It only says
    /// "delivered to a live dialog", so the phone button is consumed and need not
    /// retry. This is what lets the inject side stop scraping the pty to GUESS the
    /// outcome — the guess (and its unrecoverable false-positive) is gone.
    Delivered,
    /// (Multi-select tab, v0.2.20, Astra r2.) SOME of the tab's toggle digits
    /// went in, then a write failed: the tab may hold only part of the ticked
    /// set. Never retyped (toggles would flip back); the batch must be
    /// checked and submitted at the PC.
    PartlyTyped,
    /// (Multi-question, 0.2.16.) This tab's digit went into the dialog, but the
    /// batch could NOT be confirmed submitted: the tab bar was unreadable
    /// afterwards, or the walk onto Submit did not land there. The row is
    /// marked delivered (never retype the digit) but the button stays LIVE — a
    /// later tap on it, or on any delivered sibling once the whole batch is
    /// delivered, performs a submit-only recovery (`inject_submit_only`).
    SubmitPending,
    /// The dialog was never found: the selector chrome did not appear within the
    /// budget (already answered/closed, still connecting, or the attach failed).
    /// NOTHING was typed. The phone reports this as retryable and records nothing;
    /// the row stays open for another surface, and the hook settles it if an
    /// answer lands, else it expires.
    Unreachable,
}

/// Answer a background fork's native single-select dialog by option index,
/// but — when `verify_present` — ONLY if the selector is still showing AND
/// `still_authorized()` says THIS question is still the fork's open one, the
/// safety the "谁先抢答" design rests on. A pty child execs `claude attach
/// <id>`; the parent waits for the selector chrome, re-checks `still_authorized`
/// (the generic chrome cannot tell one question's dialog from the next's, so the
/// DB row's status is the identity check), and only then types the option's
/// number + Enter. With `verify_present` false it always injects — for the
/// manual command, where the caller vouches the dialog is up.
/// `multi` names the tab when the dialog is a multi-question one: the injector
/// navigates there and types the digit only (the dialog moves on by itself);
/// `None` is the single-question dialog, answered with digit + Enter.
pub(crate) fn inject_option(
    session_id: &str,
    index: usize,
    verify_present: bool,
    multi: Option<MultiTab>,
    still_authorized: impl Fn() -> bool,
) -> Result<InjectOutcome> {
    let (connect, settle) = default_waits();
    inject_option_timed_multi(
        session_id,
        index,
        verify_present,
        connect,
        SELECTOR_KEY_GAP,
        settle,
        multi,
        still_authorized,
    )
}

/// The manual-command path: inject keystrokes with no presence check.
pub(crate) fn inject_via_attach(session_id: &str, keystrokes: &[u8]) -> Result<()> {
    let (connect, settle) = default_waits();
    with_attach_pty(session_id, |master| {
        drain_capture(master, connect);
        write_all(master, keystrokes)?;
        drain_capture(master, settle);
        Ok(())
    })
}

/// One tab of a multi-question dialog to answer: the injector navigates to
/// tab `seq` (0-based, of `total`) before typing. `None` = an ordinary
/// single-question dialog, which has no tab bar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct MultiTab {
    pub(crate) seq: usize,
    pub(crate) total: usize,
}

/// What a multi-question dialog's tab bar says on the current screen. The bar
/// is `← ☐ Color ☐ Size ✔ Submit →` (measured 2026-09-12): `☐` marks an
/// UNANSWERED tab, `☒` an ANSWERED one, and the tab painted with the highlight
/// background is the CURRENT one. Parsed from the LAST bar in the frame — a
/// forced repaint redraws it whole.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct TabBar {
    pub(crate) answered: usize,
    pub(crate) unanswered: usize,
    /// The current tab as painted, e.g. `☐ Color`, `☒ Size`, `✔ Submit`.
    pub(crate) current: Option<String>,
    /// The current tab's POSITION: how many question tabs (`☐`/`☒`) precede
    /// the highlighted one — 0-based, and equal to the tab count when the
    /// Submit tab is current. This is what proves a digit lands on tab `seq`;
    /// `☐` alone only says "some unanswered tab".
    pub(crate) current_index: Option<usize>,
}

const TAB_UNANSWERED: &[u8] = b"\xe2\x98\x90"; // ☐
const TAB_ANSWERED: &[u8] = b"\xe2\x98\x92"; // ☒
/// The start of the SGR that paints a background under the current tab —
/// `ESC [ 48 ;` — whatever colour depth follows (`2;r;g;b` truecolor when
/// COLORTERM=truecolor, `5;n` in the 256-colour fallback). No other tab
/// carries a background, so the LAST such SGR in the bar marks the current
/// tab. Never match a full colour value: it depends on the environment the
/// attach client happens to run in.
const TAB_HIGHLIGHT_PREFIX: &[u8] = b"\x1b[48;";
const TAB_SUBMIT: &[u8] = b"Submit";
const KEY_LEFT: &[u8] = b"\x1b[D";
const KEY_RIGHT: &[u8] = b"\x1b[C";

fn rfind(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).rposition(|w| w == needle)
}

fn count(hay: &[u8], needle: &[u8]) -> usize {
    hay.windows(needle.len()).filter(|w| *w == needle).count()
}

/// Where the LAST tab bar starts: an `←` arrow followed (past spaces and
/// control sequences) by a tab marker `☐`/`☒`. A bare `←` in an option's
/// label or description (「← 返回上一级」) is not the bar (Sol r16) — cutting
/// there would drop the boxes drawn before it.
fn last_bar_arrow(frame: &[u8]) -> Option<usize> {
    const ARROW: &[u8] = "\u{2190}".as_bytes();
    let mut end = frame.len();
    while let Some(at) = rfind(&frame[..end], ARROW) {
        let mut i = at + ARROW.len();
        loop {
            if frame.get(i) == Some(&b' ') {
                i += 1;
            } else if frame.get(i) == Some(&0x1b) && frame.get(i + 1) == Some(&b'[') {
                let mut j = i + 2;
                while j < frame.len() && (0x30..=0x3f).contains(&frame[j]) {
                    j += 1;
                }
                if j >= frame.len() {
                    break;
                }
                i = j + 1;
            } else {
                break;
            }
        }
        if frame[i.min(frame.len())..].starts_with(TAB_UNANSWERED)
            || frame[i.min(frame.len())..].starts_with(TAB_ANSWERED)
        {
            return Some(at);
        }
        end = at;
    }
    None
}

/// Read the tab bar from a captured frame (see [`TabBar`]). `None` when no
/// tab bar is on screen — a single-question dialog, or nothing painted yet.
/// Both drawings of the bar are read: the `← ☐ … ✔ Submit →` one, and the
/// `Ask  Color ✔  Size  Submit` one Claude Code draws since 2.1.340
/// ([`ask_bar_state`])
/// — off the last complete repaint ([`last_repaint`]).
pub(crate) fn tab_bar_state(frame: &[u8]) -> Option<TabBar> {
    // A dialog drawn the newer way is read the newer way ONLY (Sol v0.2.33
    // r5): if its repaint is not whole yet, or its bar does not parse, the
    // answer is "unreadable — read again", never a fall back to the `☐`/`☒`
    // parser, which a `☐` and a `Submit` in the conversation above could
    // satisfy with a bar that is not there.
    if !ask_style(frame) {
        return marker_bar_state(frame);
    }
    let repaint = last_repaint(frame)?;
    if touches_dialog(repaint.after) {
        return None;
    }
    ask_bar_state(repaint.frame)
}

/// Is the dialog on this capture drawn the newer way? Claude Code 2.1.340
/// and 2.1.346 open the dialog with a rule across the screen and, on the
/// next line, two columns in, a bold `Ask` ([`ASK_HEADER`]; measured
/// 2026-12-13, bare and terminal environments alike); 2.1.335 and 2.1.330
/// draw the `☐`/`☒` bar and no `Ask`.
///
/// The WHOLE opening is asked for, not the bold `Ask` alone (v0.2.34): text
/// in the conversation above an older dialog may be a bold `Ask…` too — a
/// bold **AskUserQuestion**, say — and taking that for the newer drawing
/// shut the older parser out, so a real `☐`/`☒` bar could not be read.
fn ask_style(capture: &[u8]) -> bool {
    rfind(capture, ASK_HEADER).is_some()
}

/// The part of a repaint that is the dialog itself: from its bold `Ask` on
/// (the whole repaint when there is none). What is drawn above it is the
/// conversation, and a task list quoted there — `1. [ ] todo`, its unstyled
/// spaces written as cursor jumps — has the very shape of a checkbox row
/// (Sol v0.2.33 r5): it must not be counted with the dialog's own rows.
fn dialog_part(repaint: &[u8]) -> &[u8] {
    &repaint[rfind(repaint, ASK_BAR).unwrap_or(0)..]
}

/// The bold `Ask` that opens the dialog's first line since Claude Code
/// 2.1.340 — the tab bar of a multi-question dialog (`Ask  Color  Size
/// Submit`), or `Ask · <header>` for a single question.
const ASK_BAR: &[u8] = b"\x1b[1mAsk";
/// How the newer dialog opens: the end of the rule drawn across the screen
/// (`─`), the move to the next line two columns in, then [`ASK_BAR`].
const ASK_HEADER: &[u8] = "\u{2500}\r\x1b[2C\x1b[1B\x1b[1mAsk".as_bytes();
const SGR_REVERSE: &[u8] = b"\x1b[7m";
const SGR_REVERSE_OFF: &[u8] = b"\x1b[27m";
/// After an answered tab's name on the 2.1.346 bar.
const ASK_TAB_DONE: char = '\u{2714}';

/// Display columns of `ch` on the bar — for the characters whose width is
/// CERTAIN, and `None` for everything else. The 2.1.346 bar is read by
/// columns ([`ask_bar_state`]), so a width guessed wrong would merge two
/// tabs or split one (Sol v0.2.33 r4: a combining accent is zero columns
/// wide). Known: printable ASCII and Latin letters, general punctuation and
/// arrows (1 column), CJK ideographs, kana, CJK punctuation, Hangul and the
/// full-width forms (2 columns). Not known: combining marks, emoji, symbols.
fn bar_char_cells(ch: char) -> Option<usize> {
    let c = ch as u32;
    let narrow = (0x20..=0x7e).contains(&c)
        || ((0xa1..=0x24f).contains(&c) && c != 0xad)
        || (0x2010..=0x2027).contains(&c)
        || (0x2030..=0x205e).contains(&c)
        || (0x2190..=0x21ff).contains(&c);
    let wide = (0x3000..=0x303e).contains(&c)
        || (0x3041..=0x3096).contains(&c)
        || (0x30a1..=0x30ff).contains(&c)
        || (0x3400..=0x4dbf).contains(&c)
        || (0x4e00..=0x9fff).contains(&c)
        || (0xac00..=0xd7a3).contains(&c)
        || (0xff01..=0xff60).contains(&c)
        || (0xffe0..=0xffe6).contains(&c);
    if narrow {
        Some(1)
    } else if wide {
        Some(2)
    } else {
        None
    }
}

/// Can a tab named `header` be read off the 2.1.346 bar without doubt? Its
/// characters must all have a certain width ([`bar_char_cells`]) and it must
/// not hold two spaces in a row — tabs are told apart by columns — and so
/// it cannot hold the `✔` that marks a tab answered either (a header ending
/// in one would read as answered while it is not: Sol v0.2.33 r4). The gate
/// asks this of every header of a fork's multi-question call BEFORE offering
/// its tabs to the phone; a call with a header that fails is answered at the
/// PC, and says so.
pub(crate) fn bar_header_is_plain(header: &str) -> bool {
    let header = header.trim();
    !header.is_empty()
        && !header.contains("  ")
        && header.chars().all(|ch| bar_char_cells(ch).is_some())
}

/// The tab bar of a multi-question dialog as Claude Code draws it since
/// 2.1.340, read off ONE repaint (measured on 2.1.340 and 2.1.346,
/// 2026-12-13; 2.1.335 still drew the `☐`/`☒` bar):
///
/// ```text
///   Ask  配色 方案 ✔  [ Toppings ✔ ]  Size  Submit
/// ```
///
/// The line starts with a bold `Ask`. The CURRENT tab is in reverse video
/// (padded by a space each side); an ANSWERED tab has ` ✔` after its name;
/// the last tab is `Submit`. There are no `☐`/`☒` and no arrows. Unstyled
/// spaces are written as cursor jumps (`ESC [ n G`), so tabs are told apart
/// by COLUMNS: words of one tab (and its ✔) sit one column apart, tabs two
/// or more. `←`/`→` clamp at the first tab and at Submit, a digit on a
/// single-select tab answers it and moves on, a digit on a multi-select tab
/// toggles and stays — all as before.
///
/// Returned in [`TabBar`]'s terms, the current tab as `☐ name` / `☒ name` /
/// `✔ Submit`, so everything that reads a bar treats both drawings alike.
/// `None` unless the line is a whole bar: at least one question tab, then
/// `Submit`, exactly one tab current — and unless every character on it has
/// a certain width ([`bar_char_cells`]). The ` ✔` is read as the answered
/// mark; a header that itself ends in `✔` cannot be told from it, which is
/// why the gate never offers such a call to the phone
/// ([`bar_header_is_plain`]).
fn ask_bar_state(render: &[u8]) -> Option<TabBar> {
    let start = rfind(render, ASK_BAR)? + ASK_BAR.len();
    let line = &render[start..];
    let line = &line[..line.iter().position(|b| *b == b'\r' || *b == b'\n')?];
    let line = std::str::from_utf8(line).ok()?;
    // A run of text on the bar: its text, the column after its last cell,
    // and whether it is in reverse video.
    struct Run {
        text: String,
        end: usize,
        reversed: bool,
    }
    let mut runs: Vec<Run> = Vec::new();
    // The column is unknown until the first cursor jump (one always follows
    // `Ask`).
    let mut col: Option<usize> = None;
    let mut reversed = false;
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if let Some(len) = csi_len(bytes, i) {
            let seq = &bytes[i..i + len];
            if seq == SGR_REVERSE {
                reversed = true;
            } else if seq == SGR_REVERSE_OFF {
                reversed = false;
            } else if seq.last() == Some(&b'G') {
                col = Some(std::str::from_utf8(&seq[2..len - 1]).ok()?.parse().ok()?);
            } else if seq.last() != Some(&b'm') {
                // Any other cursor movement: not a line we can place.
                return None;
            }
            i += len;
            continue;
        }
        let ch = line[i..].chars().next()?;
        i += ch.len_utf8();
        let at = col?;
        // A character of uncertain width — other than the answered mark
        // itself — makes every column after it uncertain: not a bar we read.
        let cells = if ch == ASK_TAB_DONE {
            1
        } else {
            bar_char_cells(ch)?
        };
        let end = at + cells;
        col = Some(end);
        match runs.last_mut() {
            // The same tab: the same video, and at most one column apart.
            Some(run) if run.reversed == reversed && at <= run.end + 1 => {
                if at == run.end + 1 {
                    run.text.push(' ');
                }
                run.text.push(ch);
                run.end = end;
            }
            _ => runs.push(Run {
                text: ch.to_string(),
                end,
                reversed,
            }),
        }
    }
    // (name, answered, current); a blank run is padding, not a tab.
    let tabs: Vec<(String, bool, bool)> = runs
        .into_iter()
        .filter_map(|run| {
            let text = run.text.trim();
            let (name, answered) = match text.strip_suffix(ASK_TAB_DONE) {
                Some(name) => (name.trim_end(), true),
                None => (text, false),
            };
            (!name.is_empty()).then(|| (name.to_string(), answered, run.reversed))
        })
        .collect();
    let (submit, questions) = tabs.split_last()?;
    if submit.0 != "Submit" || submit.1 || questions.is_empty() {
        return None;
    }
    if tabs.iter().filter(|tab| tab.2).count() != 1 {
        return None;
    }
    let current_index = tabs.iter().position(|tab| tab.2)?;
    let current = match questions.get(current_index) {
        Some((name, true, _)) => format!("\u{2612} {name}"),
        Some((name, false, _)) => format!("\u{2610} {name}"),
        None => "\u{2714} Submit".to_string(),
    };
    let answered = questions.iter().filter(|tab| tab.1).count();
    Some(TabBar {
        answered,
        unanswered: questions.len() - answered,
        current: Some(current),
        current_index: Some(current_index),
    })
}

/// The `← ☐ Color ☐ Size ✔ Submit →` bar (up to Claude Code 2.1.335).
fn marker_bar_state(frame: &[u8]) -> Option<TabBar> {
    // Anchor on the LAST "Submit" (the Submit tab, or the `Submit answers` item
    // right under it) and look back over the bar, which sits within a few
    // hundred bytes before it.
    let end = rfind(frame, TAB_SUBMIT)? + TAB_SUBMIT.len();
    // Only THIS bar: it begins with the `←` arrow, so cut there — a capture
    // that holds several repaints must not have their tabs counted together.
    let bar_start = last_bar_arrow(&frame[..end]).unwrap_or(end.saturating_sub(600));
    let seg = &frame[bar_start..end];
    let answered = count(seg, TAB_ANSWERED);
    let unanswered = count(seg, TAB_UNANSWERED);
    if answered + unanswered == 0 {
        return None;
    }
    // The current tab is the one painted with a BACKGROUND colour. Match the
    // SGR *prefix* `ESC [ 48 ;` — truecolor (`48;2;r;g;b`) or 256-colour
    // (`48;5;n`) alike. Measured 2026-09-12: the probes (a shell with
    // COLORTERM=truecolor) saw `48;2;177;185;249`, the daemon's attach (no
    // COLORTERM) got a 256-colour fallback, and an exact-bytes match found no
    // highlight at all → every phone tap "not the unanswered tab".
    let highlight_at = rfind(seg, TAB_HIGHLIGHT_PREFIX);
    let current = highlight_at.map(|at| {
        // Skip to the end of the background SGR itself (its `m`), whatever
        // colour value it carries, then the SGRs that follow it.
        let sgr_end = seg[at..]
            .iter()
            .position(|b| *b == b'm')
            .map(|p| at + p + 1)
            .unwrap_or(seg.len());
        let mut rest = &seg[sgr_end..];
        // The highlight is followed by more SGR codes (the black foreground)
        // before the tab's text; skip them.
        while rest.starts_with(b"\x1b[") {
            match rest.iter().position(|b| *b == b'm') {
                Some(p) => rest = &rest[p + 1..],
                None => break,
            }
        }
        let text_end = rest.iter().position(|b| *b == 0x1b).unwrap_or(rest.len());
        String::from_utf8_lossy(&rest[..text_end.min(32)])
            .trim()
            .to_string()
    });
    let current_index =
        highlight_at.map(|at| count(&seg[..at], TAB_ANSWERED) + count(&seg[..at], TAB_UNANSWERED));
    Some(TabBar {
        answered,
        unanswered,
        current,
        current_index,
    })
}

/// The ticked boxes of a multi-select tab on a captured frame (0-based option
/// indexes), from the LAST bar on (option lines follow the bar). A forced
/// repaint draws each option as `N.`, a cursor-positioning sequence, then
/// `[✔]` (ticked) or `[` + a cursor jump + `]` (clear) — measured on Claude
/// Code 2.1.330, 2026-11-23. Matched on the RAW bytes and only in that shape
/// (Sol r5): the number must be followed by at least one control sequence
/// before `[`, and an empty box must be a control sequence between the
/// brackets, so label or description text such as a literal `2.[]` can never
/// pass for a box. `None` when no checkbox is on screen.
pub(crate) fn checked_boxes(frame: &[u8]) -> Option<std::collections::BTreeSet<usize>> {
    let rows = box_rows(frame);
    if rows.is_empty() {
        return None;
    }
    Some(
        rows.into_iter()
            .filter(|(_, on)| *on)
            .map(|(i, _)| i)
            .collect(),
    )
}

/// Every checkbox row read off a captured frame — option index → ticked —
/// in the shape [`checked_boxes`] describes; the LAST drawing of each row
/// wins. A row that is absent was NOT READ: that is not the same as a row
/// read and found clear.
fn box_rows(frame: &[u8]) -> std::collections::BTreeMap<usize, bool> {
    box_row_draws(&frame[last_bar_arrow(frame).unwrap_or(0)..])
        .into_iter()
        .collect()
}

/// Every DRAWING of a checkbox row in `seg`, in order: `(option index,
/// ticked)`. A row repainted twice appears twice.
fn box_row_draws(seg: &[u8]) -> Vec<(usize, bool)> {
    const TICK: &[u8] = "\u{2714}".as_bytes();
    // Length of the CSI sequence at `at` (ESC [ params final), if any.
    let csi = |at: usize| -> Option<usize> {
        if seg.get(at) != Some(&0x1b) || seg.get(at + 1) != Some(&b'[') {
            return None;
        }
        let mut i = at + 2;
        while i < seg.len() && (0x30..=0x3f).contains(&seg[i]) {
            i += 1;
        }
        (i < seg.len() && (0x40..=0x7e).contains(&seg[i])).then_some(i + 1 - at)
    };
    let mut seen = Vec::new();
    let mut i = 0;
    while i + 1 < seg.len() {
        let digit = seg[i];
        if !(b'1'..=b'9').contains(&digit) || seg[i + 1] != b'.' {
            i += 1;
            continue;
        }
        let mut j = i + 2;
        let mut sequences = 0;
        while let Some(len) = csi(j) {
            j += len;
            sequences += 1;
        }
        if sequences == 0 || seg.get(j) != Some(&b'[') {
            i += 1;
            continue;
        }
        j += 1;
        let ticked = if seg[j..].starts_with(TICK) {
            j += TICK.len();
            Some(true)
        } else if let Some(len) = csi(j) {
            j += len;
            Some(false)
        } else {
            None
        };
        match ticked {
            Some(on) if seg.get(j) == Some(&b']') => {
                seen.push((usize::from(digit - b'1'), on));
                i = j + 1;
            }
            _ => i += 1,
        }
    }
    seen
}

/// The tab bar and — for a multi-select tab of `boxes` options — its ticked
/// boxes, off ONE capture.
///
/// On the `☐`/`☒` bar both come from the accumulated bytes, as they always
/// have. On the 2.1.346 bar both come from the SAME repaint — the last
/// complete one ([`last_repaint`]) — and the boxes only when it holds every
/// option row exactly once; and if anything written after that repaint may
/// have redrawn the dialog, the capture is unreadable (the rule of
/// [`single_screen_state`]) and is read again.
fn tab_screen_state(
    capture: &[u8],
    boxes: Option<usize>,
) -> (Option<TabBar>, Option<std::collections::BTreeSet<usize>>) {
    // The newer drawing is read the newer way only — see `tab_bar_state`.
    if !ask_style(capture) {
        let bar = marker_bar_state(capture);
        let seen = match (&bar, boxes) {
            (Some(_), Some(_)) => checked_boxes(capture),
            _ => None,
        };
        return (bar, seen);
    }
    let Some(repaint) = last_repaint(capture) else {
        return (None, None);
    };
    if touches_dialog(repaint.after) {
        return (None, None);
    }
    let seen = boxes.and_then(|options| exact_box_rows(dialog_part(repaint.frame), options));
    (ask_bar_state(repaint.frame), seen)
}

/// The ticked boxes of ONE render, if it draws every one of the `options`
/// option rows exactly once: a row missing was not read (it is not "clear"),
/// and a row drawn twice is not one render of this dialog.
fn exact_box_rows(render: &[u8], options: usize) -> Option<std::collections::BTreeSet<usize>> {
    let draws = box_row_draws(render);
    let complete =
        options > 0 && (0..options).all(|i| draws.iter().filter(|(row, _)| *row == i).count() == 1);
    complete.then(|| {
        draws
            .iter()
            .filter(|(_, on)| *on)
            .map(|(row, _)| *row)
            .collect()
    })
}

/// Repaint and read the tab bar and — for a multi-select tab of `boxes`
/// options — its ticked boxes FROM THE SAME CAPTURE, retrying like
/// [`read_bar`].
fn read_tab_screen(
    master: RawFd,
    key_gap: Duration,
    tries: usize,
    boxes: Option<usize>,
) -> (Option<TabBar>, Option<std::collections::BTreeSet<usize>>) {
    let mut acc = Vec::new();
    let mut last = (None, None);
    for _ in 0..tries {
        force_repaint(master);
        acc.extend(drain_capture(master, key_gap * 6));
        let (bar, seen) = tab_screen_state(&acc, boxes);
        let complete = bar.is_some() && (boxes.is_none() || seen.is_some());
        last = (bar, seen);
        if complete {
            break;
        }
    }
    last
}

/// Repaint and read the tab bar, retrying a few times: right after a key the
/// dialog may still be redrawing, and an unreadable bar must never be taken
/// for "nothing left to do".
fn read_bar(master: RawFd, key_gap: Duration, tries: usize) -> Option<TabBar> {
    // Accumulate across tries: a slow repaint may straddle two reads, and the
    // parser takes the LAST bar in the buffer, so keeping earlier bytes can
    // only help. Each try holds the nudged size (see `force_repaint`) and then
    // waits long enough for a real `claude attach` to repaint.
    let mut acc = Vec::new();
    for _ in 0..tries {
        force_repaint(master);
        acc.extend(drain_capture(master, key_gap * 6));
        if let Some(bar) = tab_bar_state(&acc) {
            return Some(bar);
        }
    }
    None
}

/// Every tab is answered: walk `→` onto the Submit tab (it clamps there),
/// CONFIRM the bar now says Submit is current, then Enter — which returns all
/// the answers. Enter is never sent blind: if the bar cannot be read, or is not
/// on Submit (the dialog closed meanwhile), nothing is pressed and the next
/// tap's opening check submits instead. Always `Delivered` — the digit that
/// brought us here is already in the dialog.
fn submit_batch(
    master: RawFd,
    session_id: &str,
    tab: MultiTab,
    key_gap: Duration,
    settle_wait: Duration,
    still_authorized: &dyn Fn() -> bool,
) -> InjectOutcome {
    submit_batch_with(
        master,
        session_id,
        tab,
        key_gap,
        settle_wait,
        still_authorized,
        false,
    )
}

/// [`submit_batch`], optionally PARTIAL (v0.2.20,「提交已答的」): the bar must
/// still be exactly `total` tabs with at least one answered, and the Submit tab
/// must be current — its default item is `1. Submit answers` even with tabs
/// unanswered (measured 2026-11-23: "⚠ Some questions are unanswered", then
/// `❯ 1. Submit answers` / `2. Cancel`), so Enter returns the answered ones.
fn submit_batch_with(
    master: RawFd,
    session_id: &str,
    tab: MultiTab,
    key_gap: Duration,
    settle_wait: Duration,
    still_authorized: &dyn Fn() -> bool,
    allow_partial: bool,
) -> InjectOutcome {
    for _ in 0..tab.total {
        // Every arrow is a key into the dialog the PC may be using: ask
        // before each one (Sol r9), not only before the Enter.
        if !still_authorized() {
            ilog(format!(
                "inject {}: revoked while walking to Submit -> SubmitPending",
                short_id(session_id),
            ));
            return InjectOutcome::SubmitPending;
        }
        if write_all(master, KEY_RIGHT).is_err() {
            break;
        }
        drain_capture(master, key_gap);
    }
    // Bind the Enter to OUR batch: every one of exactly `total` tabs answered,
    // nothing unanswered, and the highlighted tab is the one PAST the last
    // question — Submit sits at index `total`. A later all-answered dialog of
    // another size fails this; one of the same size is caught by the
    // authorization re-check below (a new batch settles our row first).
    let on_our_submit = matches!(
        read_bar(master, key_gap, 3),
        Some(b)
            if b.answered + b.unanswered == tab.total
                && (if allow_partial { b.answered >= 1 } else { b.unanswered == 0 })
                && b.current_index == Some(tab.total)
                && b.current.as_deref().is_some_and(|c| c.contains("Submit"))
    );
    if !on_our_submit {
        ilog(format!(
            "inject {}: all tabs answered but the bar is not our Submit -> Enter withheld -> SubmitPending",
            short_id(session_id),
        ));
        return InjectOutcome::SubmitPending;
    }
    if !still_authorized() {
        ilog(format!(
            "inject {}: revoked right before submit -> Enter withheld -> SubmitPending",
            short_id(session_id),
        ));
        return InjectOutcome::SubmitPending;
    }
    match write_all(master, b"\r") {
        Ok(()) => {
            ENTER_SENT.with(|sent| sent.set(true));
            ilog(format!(
                "inject {}: all {} tabs answered -> submitted -> Delivered",
                short_id(session_id),
                tab.total,
            ));
            drain_capture(master, settle_wait);
            InjectOutcome::Delivered
        }
        Err(err) => {
            ilog(format!(
                "inject {}: submit enter failed ({err}) -> SubmitPending",
                short_id(session_id),
            ));
            InjectOutcome::SubmitPending
        }
    }
}

/// Move a multi-question dialog to tab `seq`: `←`×total first (the bar CLAMPS
/// at the first tab — measured, no wrap — so this is a deterministic reset
/// whatever tab the fork or a person at the keyboard left it on), then
/// `→`×seq. Returns the bar as repainted after the move, so the caller can
/// verify it landed on an UNANSWERED tab before typing anything.
fn navigate_to_tab(
    master: RawFd,
    tab: MultiTab,
    key_gap: Duration,
    still_authorized: &dyn Fn() -> bool,
) -> Result<Option<TabBar>> {
    // Keep every byte the arrows produce too: each arrow redraws the bar with
    // the highlight moved, and the parser reads the LAST bar, so the buffer
    // reflects where the highlight ended up even if the final repaint is slow.
    // Every arrow asks first (Sol r9): a revoked walk stops — `None` reads as
    // "not on our tab" and nothing more is typed.
    let mut acc = Vec::new();
    for _ in 0..tab.total {
        if !still_authorized() {
            return Ok(None);
        }
        write_all(master, KEY_LEFT)?;
        acc.extend(drain_capture(master, key_gap));
    }
    for _ in 0..tab.seq {
        if !still_authorized() {
            return Ok(None);
        }
        write_all(master, KEY_RIGHT)?;
        acc.extend(drain_capture(master, key_gap));
    }
    force_repaint(master);
    acc.extend(drain_capture(master, key_gap * 6));
    Ok(tab_bar_state(&acc))
}

/// Submit-only recovery for a multi-question dialog whose tabs are ALL already
/// answered — each digit delivered, or finished at the keyboard — but whose
/// batch was never confirmed submitted (`SubmitPending`): attach, and if the
/// bar shows exactly `total` tabs all answered, walk onto Submit and press
/// Enter (`submit_batch`, which binds and re-authorizes on its own). NOTHING is
/// ever retyped. `Unreachable` (retryable) when the dialog is not up, is not an
/// all-answered `total`-tab bar, or the bar cannot be read.
pub(crate) fn inject_submit_only(
    session_id: &str,
    total: usize,
    still_authorized: impl Fn() -> bool,
) -> Result<InjectOutcome> {
    let (connect, settle) = default_waits();
    with_attach_pty(session_id, |master| {
        let (intro, present) = wait_for_chrome(master, connect, true);
        if !present {
            ilog(format!(
                "submit-only {}: intro {}B no dialog -> Unreachable",
                short_id(session_id),
                intro.len(),
            ));
            return Ok(InjectOutcome::Unreachable);
        }
        if !still_authorized() {
            ilog(format!(
                "submit-only {}: not authorized -> Unreachable",
                short_id(session_id),
            ));
            return Ok(InjectOutcome::Unreachable);
        }
        let all_answered = matches!(
            read_bar(master, SELECTOR_KEY_GAP, 3),
            Some(b) if b.answered == total && b.unanswered == 0
        );
        if !all_answered {
            ilog(format!(
                "submit-only {}: not an all-answered {total}-tab bar -> Unreachable",
                short_id(session_id),
            ));
            return Ok(InjectOutcome::Unreachable);
        }
        Ok(submit_batch(
            master,
            session_id,
            MultiTab { seq: 0, total },
            SELECTOR_KEY_GAP,
            settle,
            &still_authorized,
        ))
    })
}

/// 「提交已答的」for a background fork (v0.2.20): attach, and if the bar shows
/// exactly `total` tabs with at least one answered, walk onto Submit and press
/// Enter — the unanswered tabs go back to Claude empty. Nothing is typed into
/// any tab. `Unreachable` (retryable) when the dialog is not up, the bar is
/// not a `total`-tab bar, nothing is answered yet, or it cannot be read;
/// `SubmitPending` when Enter was withheld at the last check.
pub(crate) fn inject_submit_partial(
    session_id: &str,
    total: usize,
    still_authorized: impl Fn() -> bool,
) -> Result<InjectOutcome> {
    let (connect, settle) = default_waits();
    with_attach_pty(session_id, |master| {
        let (intro, present) = wait_for_chrome(master, connect, true);
        if !present {
            ilog(format!(
                "submit-partial {}: intro {}B no dialog -> Unreachable",
                short_id(session_id),
                intro.len(),
            ));
            return Ok(InjectOutcome::Unreachable);
        }
        if !still_authorized() {
            return Ok(InjectOutcome::Unreachable);
        }
        let ours = matches!(
            read_bar(master, SELECTOR_KEY_GAP, 3),
            Some(b) if b.answered + b.unanswered == total && b.answered >= 1
        );
        if !ours {
            ilog(format!(
                "submit-partial {}: not a {total}-tab bar with an answer -> Unreachable",
                short_id(session_id),
            ));
            return Ok(InjectOutcome::Unreachable);
        }
        Ok(submit_batch_with(
            master,
            session_id,
            MultiTab { seq: 0, total },
            SELECTOR_KEY_GAP,
            settle,
            &still_authorized,
            true,
        ))
    })
}

/// Test convenience: the single-question form of [`inject_option_timed_multi`].
#[cfg(test)]
pub(crate) fn inject_option_timed(
    session_id: &str,
    index: usize,
    verify_present: bool,
    connect_wait: Duration,
    key_gap: Duration,
    settle_wait: Duration,
    still_authorized: impl Fn() -> bool,
) -> Result<InjectOutcome> {
    inject_option_timed_multi(
        session_id,
        index,
        verify_present,
        connect_wait,
        key_gap,
        settle_wait,
        None,
        still_authorized,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn inject_option_timed_multi(
    session_id: &str,
    index: usize,
    verify_present: bool,
    connect_wait: Duration,
    key_gap: Duration,
    settle_wait: Duration,
    multi: Option<MultiTab>,
    still_authorized: impl Fn() -> bool,
) -> Result<InjectOutcome> {
    inject_tab_digits(
        session_id,
        &[index],
        None,
        verify_present,
        connect_wait,
        key_gap,
        settle_wait,
        multi,
        still_authorized,
    )
}

/// A background fork's MULTI-SELECT tab (v0.2.20): navigate to tab `tab.seq`
/// exactly as a single-select tab, then type one digit per checked option.
/// On a multi-select tab a digit TOGGLES its checkbox and the dialog stays on
/// the tab (measured 2026-11-23), so every digit lands on the same tab; the
/// tab must still read unanswered (`☐` = nothing checked) before the first,
/// so the toggles start from a clean slate. Then, as for any tab, the batch
/// is submitted once nothing is left unanswered.
pub(crate) fn inject_checked_tab(
    session_id: &str,
    indexes: &[usize],
    options: usize,
    tab: MultiTab,
    still_authorized: impl Fn() -> bool,
) -> Result<InjectOutcome> {
    if indexes.is_empty() || indexes.iter().any(|i| *i >= 9 || *i >= options) {
        return Ok(InjectOutcome::Unreachable);
    }
    let (connect, settle) = default_waits();
    inject_tab_digits(
        session_id,
        indexes,
        Some(options),
        true,
        connect,
        SELECTOR_KEY_GAP,
        settle,
        Some(tab),
        still_authorized,
    )
}

/// The hint line of a SINGLE multi-select question's dialog while the cursor
/// is on one of its option rows. That dialog has no tab bar and no `Enter to
/// select` (measured on Claude Code 2.1.340 and 2.1.346, 2026-12-13):
///
/// ```text
///   Ask · Toppings
///   SMQ: pick toppings
///   ❯ 1. [ ] ALPHA
///     2. [✔] BRAVO
///     3. [ ] Type something else
///     Submit
///   ↑/↓ to navigate · space to toggle · esc to cancel
/// ```
///
/// A digit toggles its box from any option row; `→` puts the cursor on
/// `Submit`, where the hint reads `enter to confirm` and Enter returns the
/// ticked set. On the free-text row (`Type something else`) the hint ALSO
/// reads `enter to confirm` (followed by `ctrl+g to edit …`), a digit is
/// typed as TEXT and `→` does not leave the row — so nothing is typed unless
/// this hint is the one on screen. Matched without its first letter: 2.1.340
/// wrote `Space`, 2.1.346 `space`.
const SINGLE_TOGGLE_HINT: &[u8] = b"pace to toggle";
/// The hint on the `Submit` row — and on the free-text row; see
/// [`SINGLE_TOGGLE_HINT`] and [`cursor_on_submit`].
const SINGLE_CONFIRM_HINT: &[u8] = b"nter to confirm";
/// How the hint line begins (`↑/↓ to navigate · …`).
const SINGLE_HINT_LINE: &[u8] = b"to navigate";
/// On the hint line of a MULTI-question dialog only (`←/→ to switch`).
const TABBED_HINT: &[u8] = b"to switch";
/// Only the free-text row's hint offers an external editor.
const SINGLE_EDIT_HINT: &[u8] = b" to edit";
/// The list cursor (`❯`).
const LIST_CURSOR: &[u8] = "\u{276f}".as_bytes();

/// Length of the CSI sequence (`ESC [` params final) starting at `at`, if any.
fn csi_len(bytes: &[u8], at: usize) -> Option<usize> {
    if bytes.get(at) != Some(&0x1b) || bytes.get(at + 1) != Some(&b'[') {
        return None;
    }
    let mut i = at + 2;
    while i < bytes.len() && (0x30..=0x3f).contains(&bytes[i]) {
        i += 1;
    }
    (i < bytes.len() && (0x40..=0x7e).contains(&bytes[i])).then_some(i + 1 - at)
}

/// Is the LAST list cursor on the frame the one in front of `Submit` — only
/// spaces and control sequences between `❯` and the word?
fn cursor_on_submit(frame: &[u8]) -> bool {
    let Some(at) = rfind(frame, LIST_CURSOR) else {
        return false;
    };
    let mut i = at + LIST_CURSOR.len();
    loop {
        if frame.get(i) == Some(&b' ') {
            i += 1;
        } else if let Some(len) = csi_len(frame, i) {
            i += len;
        } else {
            break;
        }
    }
    frame[i.min(frame.len())..].starts_with(TAB_SUBMIT)
}

/// What a captured frame says about a single multi-select dialog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SingleScreen {
    /// The cursor is on an option row: a digit toggles its box.
    pub(crate) on_options: bool,
    /// The cursor is on `Submit`: Enter returns the ticked set.
    pub(crate) on_submit: bool,
    /// The ticked boxes — `Some` only when EVERY one of the question's
    /// option rows was read off this frame (Sol v0.2.33 r1): a row the
    /// capture missed is not a row found clear, and a set built without it
    /// would call a correct screen a mismatch. `None` = not readable.
    pub(crate) boxes: Option<std::collections::BTreeSet<usize>>,
}

/// How a FULL repaint of the screen begins: the TUI erases the display. It
/// does so after a window-size change — which is how every reading here asks
/// for one ([`force_repaint`]) — and writes the whole screen again: the
/// conversation, then the dialog, whose last line is the hint.
const ERASE_DISPLAY: &[u8] = b"\x1b[2J";

/// The last full repaint in a capture, and what was written after it.
struct Repaint<'a> {
    /// From the erase to the cursor-park that ends the repaint.
    frame: &'a [u8],
    /// Everything after it: small updates, or nothing.
    after: &'a [u8],
}

/// The last COMPLETE full repaint in a capture: from the last
/// [`ERASE_DISPLAY`] to the first absolute cursor position after it
/// (`ESC [ row ; col H`). Inside a repaint the TUI moves only relatively
/// (`CR`, `ESC [ n C/B/G`); when the screen is written it parks the cursor
/// with absolute positions — so that sequence is the repaint's end. `None`
/// when the capture holds no erase, or the repaint that follows the last one
/// is not finished.
///
/// Both borders are control sequences the TUI itself emits: nothing in a
/// question's text can move them (Sol v0.2.33 r3), and they are there with
/// or without synchronized-update markers (`ESC [ ? 2026 h/l` — written only
/// when the environment names a terminal that supports them; the daemon's
/// attach, with its bare environment, gets none: measured 2026-12-13).
fn last_repaint(capture: &[u8]) -> Option<Repaint<'_>> {
    let body = &capture[rfind(capture, ERASE_DISPLAY)?..];
    let mut i = 0;
    while i < body.len() {
        match csi_len(body, i) {
            Some(len) => {
                let seq = &body[i..i + len];
                i += len;
                if seq.last() == Some(&b'H') && seq.contains(&b';') {
                    return Some(Repaint {
                        frame: &body[..i],
                        after: &body[i..],
                    });
                }
            }
            None => i += 1,
        }
    }
    None
}

/// Could these bytes have redrawn part of the dialog — a bracket (outside a
/// control sequence), a tick or the list cursor? A render that has none of
/// them (a status line's clock, say) leaves the dialog as it was drawn.
fn touches_dialog(bytes: &[u8]) -> bool {
    const TICK: &[u8] = "\u{2714}".as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if let Some(len) = csi_len(bytes, i) {
            i += len;
            continue;
        }
        if matches!(bytes[i], b'[' | b']')
            || bytes[i..].starts_with(TICK)
            || bytes[i..].starts_with(LIST_CURSOR)
        {
            return true;
        }
        i += 1;
    }
    false
}

/// Read a single multi-select dialog off a capture. `options` is how many
/// options the question has. `None` when the capture holds no complete
/// repaint, or that repaint does not show the dialog's hint.
///
/// Only ONE repaint is read, never a mix (Sol v0.2.33 r1–r3): the last
/// complete one ([`last_repaint`]). Within it the dialog's own hint is the
/// last one (its bottom line) and every option row is drawn once. The
/// reading is `boxes: None` (unreadable — read again) when that repaint does
/// not hold every option row exactly once, or when anything written after
/// it may have redrawn part of the dialog.
pub(crate) fn single_screen_state(capture: &[u8], options: usize) -> Option<SingleScreen> {
    let repaint = last_repaint(capture)?;
    let mut screen = single_render_state(repaint.frame, options)?;
    if touches_dialog(repaint.after) {
        screen.boxes = None;
    }
    Some(screen)
}

/// [`single_screen_state`] for the bytes of ONE repaint.
fn single_render_state(render: &[u8], options: usize) -> Option<SingleScreen> {
    // The LAST hint in the render is the dialog's own bottom line; the same
    // words in an option's description are drawn above it.
    let toggle = rfind(render, SINGLE_TOGGLE_HINT);
    let confirm = rfind(render, SINGLE_CONFIRM_HINT);
    let hint_at = toggle.max(confirm)?;
    // A MULTI-question dialog's multi-select tab ends in the same toggle
    // hint, but its hint line offers `←/→ to switch` first (measured on
    // 2.1.346: `↑/↓ to navigate · ←/→ to switch · space to toggle · …`).
    // That dialog is never this question's. Only the hint line itself is
    // looked at — from its `to navigate` on — not the text above it.
    let line_from = rfind(&render[..hint_at], SINGLE_HINT_LINE).unwrap_or(hint_at);
    if rfind(&render[line_from..hint_at], TABBED_HINT).is_some() {
        return None;
    }
    let on_options = toggle > confirm;
    let on_submit = confirm > toggle
        && rfind(&render[hint_at..], SINGLE_EDIT_HINT).is_none()
        && cursor_on_submit(render);
    Some(SingleScreen {
        on_options,
        on_submit,
        boxes: exact_box_rows(dialog_part(render), options),
    })
}

/// How many repaints a reading of the single dialog may take.
const SINGLE_READ_TRIES: usize = 4;

/// Repaint and read the single multi-select dialog. Each try is judged on
/// ITS OWN capture — never on bytes kept from an earlier try, whose rows
/// could be stale (Sol v0.2.33 r1) — and a capture counts only when it holds
/// the hint AND every option row; anything less is read again. Returns the
/// first complete reading, else the last incomplete one (`boxes: None`, or
/// `None` when no dialog was seen at all).
fn read_single_screen(master: RawFd, key_gap: Duration, options: usize) -> Option<SingleScreen> {
    let mut last = None;
    for _ in 0..SINGLE_READ_TRIES {
        force_repaint(master);
        let capture = drain_capture(master, key_gap * 6);
        last = single_screen_state(&capture, options);
        if last.as_ref().is_some_and(|s| s.boxes.is_some()) {
            break;
        }
    }
    last
}

/// A background fork's SINGLE multi-select question (v0.2.33): tick the
/// phone's boxes in its dialog and submit it. See [`SINGLE_TOGGLE_HINT`] for
/// the dialog. Every step is read back off the screen before the next:
///
/// 1. the dialog is up, with the cursor on an option row and every box
///    verifiably clear (a toggle is relative — a box the keyboard ticked
///    would be flipped off) — otherwise nothing is typed: `Unreachable`;
/// 2. one digit per ticked option, the boxes on screen equal to the set typed
///    so far after each — otherwise `PartlyTyped` (never retyped, the PC has
///    the question);
/// 3. `→`, then the cursor is on `Submit` with exactly our boxes ticked, then
///    Enter — otherwise `SubmitPending` (the ticks are in; only the Submit is
///    owed, see [`inject_single_submit_only`]).
///
/// `still_authorized` is asked before every key, as for a batch tab.
pub(crate) fn inject_single_checked(
    session_id: &str,
    indexes: &[usize],
    options: usize,
    still_authorized: impl Fn() -> bool,
) -> Result<InjectOutcome> {
    let (connect, settle) = default_waits();
    inject_single_checked_timed(
        session_id,
        indexes,
        options,
        connect,
        SELECTOR_KEY_GAP,
        settle,
        still_authorized,
    )
}

fn inject_single_checked_timed(
    session_id: &str,
    indexes: &[usize],
    options: usize,
    connect_wait: Duration,
    key_gap: Duration,
    settle_wait: Duration,
    still_authorized: impl Fn() -> bool,
) -> Result<InjectOutcome> {
    if indexes.is_empty() || indexes.iter().any(|i| *i >= 9 || *i >= options) {
        return Ok(InjectOutcome::Unreachable);
    }
    with_attach_pty(session_id, |master| {
        let (intro, present) = wait_for_frame(master, connect_wait, Some(REPAINT_EVERY), |acc| {
            single_screen_state(acc, options).is_some()
        });
        if !present {
            ilog(format!(
                "inject-single {}: intro {}B no dialog -> Unreachable",
                short_id(session_id),
                intro.len(),
            ));
            return Ok(InjectOutcome::Unreachable);
        }
        // The wait may have taken seconds: the row's status is the question
        // identity the screen cannot give (see `inject_tab_digits`).
        if !still_authorized() {
            ilog(format!(
                "inject-single {}: question no longer the fork's open one -> Unreachable",
                short_id(session_id),
            ));
            return Ok(InjectOutcome::Unreachable);
        }
        let clear = std::collections::BTreeSet::new();
        let screen = read_single_screen(master, key_gap, options);
        if !matches!(&screen, Some(s) if s.on_options && s.boxes.as_ref() == Some(&clear)) {
            ilog(format!(
                "inject-single {}: not a clear dialog with the cursor on an option ({screen:?}) -> Unreachable",
                short_id(session_id),
            ));
            return Ok(InjectOutcome::Unreachable);
        }
        // The LAST check before the first digit is the authorization: it
        // follows the screen read, so a key pressed at the PC during that
        // read is caught by the caller's fence here.
        if !still_authorized() {
            ilog(format!(
                "inject-single {}: revoked after the screen read -> Unreachable",
                short_id(session_id),
            ));
            return Ok(InjectOutcome::Unreachable);
        }
        let mut expected = std::collections::BTreeSet::new();
        for (n, index) in indexes.iter().enumerate() {
            // A toggle already went in: any doubt from here on is
            // `PartlyTyped` — the PC gets the question, nothing is retyped.
            if n > 0 && !still_authorized() {
                ilog(format!(
                    "inject-single {}: revoked after {n} toggles -> PartlyTyped",
                    short_id(session_id),
                ));
                return Ok(InjectOutcome::PartlyTyped);
            }
            if let Err(err) = write_all(master, &option_digits(*index)) {
                if n == 0 {
                    return Err(err);
                }
                ilog(format!(
                    "inject-single {}: toggles cut short after {n} ({err}) -> PartlyTyped",
                    short_id(session_id),
                ));
                return Ok(InjectOutcome::PartlyTyped);
            }
            drain_capture(master, key_gap);
            expected.insert(*index);
            let screen = read_single_screen(master, key_gap, options);
            if !matches!(&screen, Some(s) if s.on_options && s.boxes.as_ref() == Some(&expected)) {
                ilog(format!(
                    "inject-single {}: after toggle {}: {screen:?} != expected {expected:?} -> PartlyTyped",
                    short_id(session_id),
                    n + 1,
                ));
                return Ok(InjectOutcome::PartlyTyped);
            }
        }
        Ok(submit_single(
            master,
            session_id,
            &expected,
            options,
            false,
            key_gap,
            settle_wait,
            &still_authorized,
        ))
    })
}

/// Submit a single multi-select dialog whose boxes are exactly `expected`:
/// `→` onto `Submit` (unless the cursor is `already_there`), CONFIRM on
/// screen that the cursor is on `Submit` and the boxes are still ours, then
/// Enter. Enter is never sent blind — on the free-text row it would not
/// submit, and after a tick changed at the keyboard the answer is the PC's.
#[allow(clippy::too_many_arguments)]
fn submit_single(
    master: RawFd,
    session_id: &str,
    expected: &std::collections::BTreeSet<usize>,
    options: usize,
    already_there: bool,
    key_gap: Duration,
    settle_wait: Duration,
    still_authorized: &dyn Fn() -> bool,
) -> InjectOutcome {
    if !already_there {
        if !still_authorized() {
            ilog(format!(
                "inject-single {}: revoked before the walk to Submit -> SubmitPending",
                short_id(session_id),
            ));
            return InjectOutcome::SubmitPending;
        }
        if let Err(err) = write_all(master, KEY_RIGHT) {
            ilog(format!(
                "inject-single {}: walk to Submit failed ({err}) -> SubmitPending",
                short_id(session_id),
            ));
            return InjectOutcome::SubmitPending;
        }
        drain_capture(master, key_gap);
    }
    let screen = read_single_screen(master, key_gap, options);
    if !matches!(&screen, Some(s) if s.on_submit && s.boxes.as_ref() == Some(expected)) {
        ilog(format!(
            "inject-single {}: not on Submit with our boxes ({screen:?}, expected {expected:?}) -> Enter withheld -> SubmitPending",
            short_id(session_id),
        ));
        return InjectOutcome::SubmitPending;
    }
    if !still_authorized() {
        ilog(format!(
            "inject-single {}: revoked right before submit -> Enter withheld -> SubmitPending",
            short_id(session_id),
        ));
        return InjectOutcome::SubmitPending;
    }
    match write_all(master, b"\r") {
        Ok(()) => {
            ENTER_SENT.with(|sent| sent.set(true));
            ilog(format!(
                "inject-single {}: {expected:?} ticked -> submitted -> Delivered",
                short_id(session_id),
            ));
            drain_capture(master, settle_wait);
            InjectOutcome::Delivered
        }
        Err(err) => {
            ilog(format!(
                "inject-single {}: submit enter failed ({err}) -> SubmitPending",
                short_id(session_id),
            ));
            InjectOutcome::SubmitPending
        }
    }
}

/// Submit-only recovery for a fork's single multi-select question whose
/// ticks went in but whose Submit was never confirmed (`SubmitPending`):
/// attach, and if the dialog still shows EXACTLY the boxes the phone ticked
/// (`indexes`), put the cursor on `Submit` and press Enter. NOTHING is
/// retyped. `Unreachable` (retryable) when the dialog is not up, shows other
/// boxes, has its cursor on the free-text row, or cannot be read.
pub(crate) fn inject_single_submit_only(
    session_id: &str,
    indexes: &[usize],
    options: usize,
    still_authorized: impl Fn() -> bool,
) -> Result<InjectOutcome> {
    let (connect, settle) = default_waits();
    let expected: std::collections::BTreeSet<usize> = indexes.iter().copied().collect();
    if expected.is_empty() || expected.iter().any(|i| *i >= options) {
        return Ok(InjectOutcome::Unreachable);
    }
    with_attach_pty(session_id, |master| {
        let (intro, present) = wait_for_frame(master, connect, Some(REPAINT_EVERY), |acc| {
            single_screen_state(acc, options).is_some()
        });
        if !present {
            ilog(format!(
                "submit-single {}: intro {}B no dialog -> Unreachable",
                short_id(session_id),
                intro.len(),
            ));
            return Ok(InjectOutcome::Unreachable);
        }
        if !still_authorized() {
            ilog(format!(
                "submit-single {}: not authorized -> Unreachable",
                short_id(session_id),
            ));
            return Ok(InjectOutcome::Unreachable);
        }
        let screen = read_single_screen(master, SELECTOR_KEY_GAP, options);
        let already_there = match &screen {
            Some(s) if s.boxes.as_ref() == Some(&expected) && s.on_submit => true,
            Some(s) if s.boxes.as_ref() == Some(&expected) && s.on_options => false,
            _ => {
                ilog(format!(
                    "submit-single {}: not our ticked dialog ({screen:?}, expected {expected:?}) -> Unreachable",
                    short_id(session_id),
                ));
                return Ok(InjectOutcome::Unreachable);
            }
        };
        Ok(submit_single(
            master,
            session_id,
            &expected,
            options,
            already_there,
            SELECTOR_KEY_GAP,
            settle,
            &still_authorized,
        ))
    })
}

/// `checkboxes`: a multi-select tab of that many options — every toggle is
/// verified on screen (see [`tab_screen_state`]).
#[allow(clippy::too_many_arguments)]
fn inject_tab_digits(
    session_id: &str,
    indexes: &[usize],
    checkboxes: Option<usize>,
    verify_present: bool,
    connect_wait: Duration,
    key_gap: Duration,
    settle_wait: Duration,
    multi: Option<MultiTab>,
    still_authorized: impl Fn() -> bool,
) -> Result<InjectOutcome> {
    let Some(&index) = indexes.first() else {
        return Ok(InjectOutcome::Unreachable);
    };
    with_attach_pty(session_id, |master| {
        if !verify_present {
            // The manual/vouched path: let attach paint, type the number +
            // Enter (the caller vouches the dialog is up).
            drain_capture(master, connect_wait);
            write_all(master, &option_digits(index))?;
            drain_capture(master, key_gap);
            write_all(master, b"\r")?;
            drain_capture(master, settle_wait);
            return Ok(InjectOutcome::Delivered);
        }
        // WAIT for the fork's dialog to render, then DELIVER the keystrokes into
        // it. We do NOT scrape the screen afterwards to guess whether the fork
        // "took" the answer — the PostToolUse hook records the fork's OWN result.
        // `wait_for_chrome` accumulates until the selector chrome appears — the
        // real `claude attach` can take a second or more to connect and paint
        // (on-machine 2026-09-03: ~2s), and the chrome is scrollback-safe on a
        // fresh forkpty, so accumulating cannot be fooled by history. No chrome
        // within the budget ⇒ no live dialog ⇒ Unreachable (retryable, nothing
        // typed).
        // A multi-question dialog may be parked on its Submit tab (no selector
        // hint): count that as present ONLY when we will verify the tab bar
        // before typing, i.e. for a batch tab. The single path never does.
        let (intro, present) = wait_for_chrome(master, connect_wait, multi.is_some());
        if !present {
            ilog(format!(
                "inject {}: intro {}B no chrome -> Unreachable",
                short_id(session_id),
                intro.len(),
            ));
            return Ok(InjectOutcome::Unreachable);
        }
        // A dialog is up — but is it OURS? `wait_for_chrome` may have waited
        // seconds, during which this fork could have ANSWERED our question and
        // moved on to the NEXT one, whose generic `Enter to select` chrome is
        // indistinguishable. The gate settles our row the instant a new native
        // question opens (`settle_stale_native_questions`), so re-checking the
        // DB row's status HERE — after the chrome is up, right before we commit
        // any key — REVOKES an in-flight injection whose question is gone: we
        // must NOT drive a different question's dialog. This DB status IS the
        // question-instance identity the chrome cannot give us. Nothing has been
        // typed yet, so this bail is a clean, retryable Unreachable.
        //
        // ACCEPTED RESIDUAL (documented inherent limit, not chased): there is a
        // microsecond window between this status read and the digit write below
        // in which — only if the fork answered THIS question locally AND the
        // next question's create/settle transaction committed AND that new dialog
        // rendered AND the OS descheduled us across all of it — a key could still
        // reach a different question. Closing it fully needs a cross-process
        // SQLite writer guard held across the pty writes; for a single-user tool
        // that theoretical race is out of scope. The authoritative hook still
        // records only what the fork actually took.
        if !still_authorized() {
            ilog(format!(
                "inject {}: question no longer the fork's open one -> Unreachable",
                short_id(session_id),
            ));
            return Ok(InjectOutcome::Unreachable);
        }
        if let Some(tab) = multi {
            // ---- a tab of a multi-question dialog (0.2.16) ----------------
            // First look at the bar as it is. If EVERY tab is already answered
            // — a person finished at the keyboard, or an earlier auto-submit
            // could not read the bar — the dialog is parked on Submit with
            // nothing left to type: just submit it.
            if let Some(bar) = read_bar(master, key_gap, 3) {
                if bar.unanswered == 0 && bar.answered == tab.total {
                    ilog(format!(
                        "inject {}: all {} tabs already answered -> submitting",
                        short_id(session_id),
                        tab.total,
                    ));
                    return Ok(submit_batch(
                        master,
                        session_id,
                        tab,
                        key_gap,
                        settle_wait,
                        &still_authorized,
                    ));
                }
            }
            // Navigate to OUR tab and read the bar back. It must be an N-tab
            // bar (ours); the highlighted tab must sit at POSITION `seq` (the
            // marker count before the highlight — `☐` alone would accept ANY
            // unanswered tab, so a person moving tabs at the keyboard during
            // our navigation could otherwise put the digit on the wrong one);
            // and that tab must still be UNANSWERED (`☐`) — answered at the
            // keyboard (`☒`), our digit would land on the next tab and answer
            // the WRONG question. Anything else: nothing typed, Unreachable
            // (retryable; the hook records what the fork actually took).
            let bar = navigate_to_tab(master, tab, key_gap, &still_authorized)?;
            let on_our_unanswered_tab = matches!(
                &bar,
                Some(bar)
                    if bar.answered + bar.unanswered == tab.total
                        && bar.current_index == Some(tab.seq)
                        && bar.current.as_deref().is_some_and(|c| c.starts_with('☐'))
            );
            if !on_our_unanswered_tab {
                ilog(format!(
                    "inject {}: tab {}/{} is not the unanswered tab on screen ({bar:?}) -> Unreachable",
                    short_id(session_id),
                    tab.seq + 1,
                    tab.total,
                ));
                return Ok(InjectOutcome::Unreachable);
            }
            // The navigation took time: the fork may have moved on to a NEW
            // batch meanwhile (the gate settles our row when it opens one).
            // Re-check right before the digit, exactly as the single path does
            // after its wait — the row's status is the question identity.
            if !still_authorized() {
                ilog(format!(
                    "inject {}: question revoked during navigation -> Unreachable",
                    short_id(session_id),
                ));
                return Ok(InjectOutcome::Unreachable);
            }
            // FINAL look, right before the digit: the position snapshot above
            // was followed by a database read, and a person at the keyboard can
            // move tabs in that gap. Re-read the bar now and require the same
            // position + `☐`; what remains is the repaint-read → digit gap, the
            // same microsecond window the single-question path accepts.
            // ONE repaint read, immediately before the first digit, gives
            // both the bar and (for a multi-select tab) the boxes — no wait
            // between this check and the key (Sol r5: a separate box read
            // after the bar check left a whole repaint for a tab switch).
            let (final_bar, boxes) = read_tab_screen(master, key_gap, 3, checkboxes);
            let still_on_our_tab = matches!(
                &final_bar,
                Some(bar)
                    if bar.answered + bar.unanswered == tab.total
                        && bar.current_index == Some(tab.seq)
                        && bar.current.as_deref().is_some_and(|c| c.starts_with('☐'))
            );
            if !still_on_our_tab {
                ilog(format!(
                    "inject {}: tab {}/{} moved during the authorization check ({final_bar:?}) -> Unreachable",
                    short_id(session_id),
                    tab.seq + 1,
                    tab.total,
                ));
                return Ok(InjectOutcome::Unreachable);
            }
            // A multi-select tab starts from a VERIFIED clean slate — every box
            // on screen unticked (Sol r4): a toggle is relative, so a box the
            // keyboard ticked would be flipped off.
            if checkboxes.is_some() && boxes.as_ref() != Some(&std::collections::BTreeSet::new()) {
                ilog(format!(
                    "inject {}: tab {}/{} boxes not verifiably clear ({boxes:?}) -> Unreachable",
                    short_id(session_id),
                    tab.seq + 1,
                    tab.total,
                ));
                return Ok(InjectOutcome::Unreachable);
            }
            // The digit selects THIS tab's option and the dialog moves on by
            // itself — NO Enter here (Enter on a tab picks its highlighted
            // default, measured 2026-09-12). A multi-select tab takes one
            // toggle per checked option and stays put (v0.2.20).
            let mut expected = std::collections::BTreeSet::new();
            // The LAST check before the first digit is the authorization
            // (Sol r7): it follows the screen read, so a key pressed at the
            // PC during that read is caught by the caller's fence here.
            if !still_authorized() {
                ilog(format!(
                    "inject {}: revoked after the screen read -> Unreachable",
                    short_id(session_id),
                ));
                return Ok(InjectOutcome::Unreachable);
            }
            for (n, index) in indexes.iter().enumerate() {
                // Between toggles (Astra r3): re-authorize; the position and
                // boxes were verified by the read right after the previous
                // toggle. A toggle already went in, so any doubt is
                // `PartlyTyped`: the batch goes to the PC, nothing retyped.
                if n > 0 && !still_authorized() {
                    ilog(format!(
                        "inject {}: tab {}/{} revoked after {n} toggles -> PartlyTyped",
                        short_id(session_id),
                        tab.seq + 1,
                        tab.total,
                    ));
                    return Ok(InjectOutcome::PartlyTyped);
                }
                if let Err(err) = write_all(master, &option_digits(*index)) {
                    if n == 0 {
                        return Err(err);
                    }
                    // Some toggles are in, not all: never retype, never call
                    // it delivered (Astra r2).
                    ilog(format!(
                        "inject {}: tab {}/{} toggles cut short after {n} ({err}) -> PartlyTyped",
                        short_id(session_id),
                        tab.seq + 1,
                        tab.total,
                    ));
                    return Ok(InjectOutcome::PartlyTyped);
                }
                drain_capture(master, key_gap);
                // After EVERY toggle (the last one too): still our tab, and
                // the boxes exactly the set typed so far (Sol r4/r5). A box
                // the keyboard flipped, a tab switch, or an unreadable screen
                // stops here — before any further toggle and before the batch
                // could be submitted.
                if checkboxes.is_some() {
                    expected.insert(*index);
                    let (bar, seen) = read_tab_screen(master, key_gap, 3, checkboxes);
                    let on_tab = matches!(
                        &bar,
                        Some(b) if b.answered + b.unanswered == tab.total
                            && b.current_index == Some(tab.seq)
                    );
                    if !on_tab || seen.as_ref() != Some(&expected) {
                        ilog(format!(
                            "inject {}: tab {}/{} after toggle {}: bar {bar:?} boxes {seen:?} != expected {expected:?} -> PartlyTyped",
                            short_id(session_id),
                            tab.seq + 1,
                            tab.total,
                            n + 1,
                        ));
                        return Ok(InjectOutcome::PartlyTyped);
                    }
                }
            }
            // Was that the last unanswered tab? Then submit — `submit_batch`
            // walks onto Submit and CONFIRMS it before pressing Enter. An
            // unreadable bar here defers the submit to the next tap's opening
            // check rather than pressing anything blind.
            return Ok(match read_bar(master, key_gap, 3) {
                // Last tab answered: submit (bound + re-authorized inside).
                Some(b) if b.unanswered == 0 => submit_batch(
                    master,
                    session_id,
                    tab,
                    key_gap,
                    settle_wait,
                    &still_authorized,
                ),
                Some(_) => {
                    ilog(format!(
                        "inject {}: tab {}/{} typed -> Delivered",
                        short_id(session_id),
                        tab.seq + 1,
                        tab.total,
                    ));
                    drain_capture(master, settle_wait);
                    InjectOutcome::Delivered
                }
                // Unreadable: we cannot tell whether that was the last tab, so
                // the submit may be owed. Say so (the button stays live) rather
                // than pressing anything blind.
                None => {
                    ilog(format!(
                        "inject {}: tab {}/{} typed; bar unreadable afterwards -> SubmitPending",
                        short_id(session_id),
                        tab.seq + 1,
                        tab.total,
                    ));
                    drain_capture(master, settle_wait);
                    InjectOutcome::SubmitPending
                }
            });
        }
        // Committed: type the number, a beat (`key_gap`, so the selector buffers
        // the digit before Enter reads it — Enter on an empty buffer submits the
        // defaults), then Enter. We do NOT re-check and bail AFTER the digit: a
        // withheld Enter would strand the digit in the buffer and a retry would
        // append another. The residual — a LOCAL keyboard answer during the
        // digit→Enter beat — can send a stray Enter into THIS same fork's next
        // state, which a working fork ignores; it can no longer drive a DIFFERENT
        // question (the identity check above already ruled that out).
        write_all(master, &option_digits(index))?;
        drain_capture(master, key_gap);
        // The digit is now in the selector's buffer. If the Enter write fails
        // HERE (e.g. the attach closed → EIO), do NOT surface a retryable error —
        // a retry would append a SECOND digit to a buffer that may still hold the
        // first. Treat a post-digit failure as Delivered (NON-retryable): the
        // digit reached the live dialog and the authoritative hook settles the row
        // when the fork completes; if nothing ever submits it, the row expires. (A
        // failure of the DIGIT write above types nothing, so its `?` → retryable
        // is correct.)
        if let Err(err) = write_all(master, b"\r") {
            ilog(format!(
                "inject {}: enter write failed after digit ({err}) -> Delivered (non-retryable)",
                short_id(session_id),
            ));
            return Ok(InjectOutcome::Delivered);
        }
        drain_capture(master, settle_wait);
        ilog(format!(
            "inject {}: intro {}B chrome present, authorized -> Delivered",
            short_id(session_id),
            intro.len(),
        ));
        Ok(InjectOutcome::Delivered)
    })
}

/// Whether the AskUserQuestion selector is LIVE on the captured screen: its
/// prompt chrome (`SELECTOR_CHROME`) appears as a byte substring. Unlike the
/// option labels — which also echo into scrollback — this line is drawn only
/// while the dialog is up, so it tells a live dialog apart from history.
fn dialog_present(screen: &[u8]) -> bool {
    screen
        .windows(SELECTOR_CHROME.len())
        .any(|window| window == SELECTOR_CHROME)
}

/// A multi-question dialog parked on its Submit tab no longer shows the
/// selector hint (measured 2026-09-12: only `1. Submit answers`). It is still
/// a LIVE dialog for the paths that VERIFY the tab bar before typing (the
/// multi-tab injector and submit-only recovery) — and ONLY for them: the
/// single-question path types digit + Enter on presence alone, so for it this
/// plain text (which can also appear in transcript echo) must never count.
fn submit_tab_present(screen: &[u8]) -> bool {
    screen
        .windows(SUBMIT_CHROME.len())
        .any(|window| window == SUBMIT_CHROME)
}

/// The Submit tab's own item text — the live-dialog signature when every tab
/// is answered and the selector hint is gone.
const SUBMIT_CHROME: &[u8] = b"Submit answers";

/// Run `claude attach <id>` on a pty and hand the master fd to `drive`,
/// then always reap the child and close the fd.
fn with_attach_pty<T>(session_id: &str, drive: impl FnOnce(RawFd) -> Result<T>) -> Result<T> {
    // Everything the child needs is built HERE, in the parent, BEFORE
    // forkpty: after the fork the child may call only async-signal-safe
    // functions. This daemon is multithreaded, so a `malloc` in the child —
    // a `CString` allocation, or the PATH search `execvp` does — can deadlock
    // on an allocator lock some other thread was holding at fork time. So
    // resolve the program to an absolute path now and hand the child a ready
    // argv AND envp it only has to `execve`.
    let prog = std::ffi::CString::new(resolve_program(&attach_program())?)
        .map_err(|_| anyhow!("attach program path has an interior NUL"))?;
    let arg_attach = std::ffi::CString::new("attach").expect("literal has no NUL");
    // `claude attach` takes the SHORT 8-char job id (what `claude agents` prints
    // as `id`), NOT the full session UUID — the full UUID fails with "No job
    // matching …" and the attach exits at once (the real cause of the phone
    // inject's "no chrome → Unreachable" on-machine).
    let arg_id = std::ffi::CString::new(short_id(session_id))
        .map_err(|_| anyhow!("session id has an interior NUL"))?;
    let argv: [*const libc::c_char; 4] = [
        prog.as_ptr(),
        arg_attach.as_ptr(),
        arg_id.as_ptr(),
        std::ptr::null(),
    ];

    // Build the child's ENVIRONMENT here too, so the child only `execve`s — no
    // allocation after the fork. The daemon runs under systemd with NO `TERM`,
    // and without it `claude attach` renders a DEGRADED view with no
    // AskUserQuestion selector (no chrome) — the on-machine cause of the
    // phone-inject "no chrome → Unreachable" failure. So carry the parent's
    // environment through and ensure a `TERM` is present so the interactive
    // dialog actually paints.
    use std::os::unix::ffi::OsStrExt as _;
    let mut env_cstrings: Vec<std::ffi::CString> = Vec::new();
    let mut has_term = false;
    for (key, value) in std::env::vars_os() {
        if key.as_bytes() == b"TERM" {
            has_term = true;
        }
        let mut kv = Vec::with_capacity(key.as_bytes().len() + value.as_bytes().len() + 1);
        kv.extend_from_slice(key.as_bytes());
        kv.push(b'=');
        kv.extend_from_slice(value.as_bytes());
        if let Ok(cs) = std::ffi::CString::new(kv) {
            env_cstrings.push(cs);
        }
    }
    if !has_term {
        env_cstrings
            .push(std::ffi::CString::new("TERM=xterm-256color").expect("literal has no NUL"));
    }
    // COLORTERM too: without it the TUI falls back to 256 colours and paints
    // the multi-question tab bar's highlight as `48;5;n` instead of the
    // truecolor `48;2;r;g;b` the probes saw (the daemon's systemd environment
    // has neither TERM nor COLORTERM; measured 2026-09-12). The bar parser
    // now accepts either, but rendering exactly what the probes captured is
    // the safer of the two.
    if !env_cstrings
        .iter()
        .any(|c| c.as_bytes().starts_with(b"COLORTERM="))
    {
        env_cstrings
            .push(std::ffi::CString::new("COLORTERM=truecolor").expect("literal has no NUL"));
    }
    let mut envp: Vec<*const libc::c_char> = env_cstrings.iter().map(|c| c.as_ptr()).collect();
    envp.push(std::ptr::null());

    let mut master: RawFd = 0;
    // A real window size so the dialog lays out normally and the arrow-key
    // navigation lands where `option_keystrokes` expects.
    let winsize = libc::winsize {
        ws_row: 50,
        ws_col: 200,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let pid = unsafe {
        libc::forkpty(
            &mut master,
            std::ptr::null_mut(),
            std::ptr::null(),
            &winsize,
        )
    };
    if pid < 0 {
        return Err(anyhow!("forkpty: {}", std::io::Error::last_os_error()));
    }
    if pid == 0 {
        // Child: the pty slave is already our controlling terminal and stdio.
        // Async-signal-safe calls ONLY from here. `execve` (not `execvp`):
        // `prog` is absolute (no PATH search, no allocation) and `envp` (built
        // above with a guaranteed `TERM`) is passed explicitly so the dialog
        // renders even under the daemon's TERM-less environment. On failure, die
        // loudly.
        unsafe {
            libc::execve(prog.as_ptr(), argv.as_ptr(), envp.as_ptr());
            libc::_exit(127);
        }
    }
    let result = drive(master);
    unsafe {
        libc::kill(pid, libc::SIGKILL);
        let mut status = 0;
        // Reap, retrying only on EINTR so the child never lingers as a zombie.
        while libc::waitpid(pid, &mut status, 0) < 0 {
            if std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
                break;
            }
        }
        libc::close(master);
    }
    result
}

/// The attach client binary. Tests point this at a stub that records the
/// keystrokes it received; production uses the real `claude`.
fn attach_program() -> String {
    #[cfg(test)]
    return std::env::var("TINYCTB_TEST_ATTACH")
        .unwrap_or_else(|_| "/nonexistent/tinyctb-test-attach-unset".to_string());
    #[cfg(not(test))]
    "claude".to_string()
}

/// Resolve a program name to an absolute path in the PARENT (allocation is
/// fine here), so the forked child can `execve` with no PATH search. A name
/// that already contains a slash is taken as-is; an unresolved bare name is
/// returned unchanged so `execve` fails loudly into `_exit(127)`.
fn resolve_program(name: &str) -> Result<String> {
    // The attach client IS claude, so honour tinyCTB's authoritative resolver
    // (CLAUDE_BIN override, then discovery) — the same binary the rest of the
    // daemon spawns. An INVALID `CLAUDE_BIN` is an ERROR here, never a silent
    // fallback to some other PATH claude (that is the resolver's contract).
    // This runs in the PARENT, before forkpty, so its allocation and
    // `--version` probe are safe. Tests point `attach_program` at a stub path
    // (which has a slash), so they never reach this branch.
    #[cfg(not(test))]
    if name == "claude" {
        let resolved = crate::claude::resolve_claude_binary()?;
        return Ok(resolved.path.to_string_lossy().into_owned());
    }
    if name.contains('/') {
        return Ok(name.to_string());
    }
    if let Ok(path) = std::env::var("PATH") {
        for dir in path.split(':').filter(|dir| !dir.is_empty()) {
            let candidate = std::path::Path::new(dir).join(name);
            if candidate.is_file() {
                return Ok(candidate.to_string_lossy().into_owned());
            }
        }
    }
    Ok(name.to_string())
}

fn write_all(master: RawFd, bytes: &[u8]) -> Result<()> {
    // A pty master can accept a short write; loop until every byte is in, and
    // treat EINTR as a retry rather than a lost keystroke.
    let mut offset = 0;
    while offset < bytes.len() {
        let n = unsafe {
            libc::write(
                master,
                bytes[offset..].as_ptr() as *const libc::c_void,
                bytes.len() - offset,
            )
        };
        if n < 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return Err(anyhow!("write keystrokes: {err}"));
        }
        if n == 0 {
            return Err(anyhow!("write keystrokes: zero-length write to pty"));
        }
        offset += n as usize;
    }
    Ok(())
}

/// Read the pty for `dur`, returning what it emitted (the attach client's
/// TUI frames) so the caller can look for the dialog. Also keeps the pipe
/// from filling.
fn drain_capture(master: RawFd, dur: Duration) -> Vec<u8> {
    let deadline = Instant::now() + dur;
    let mut out = Vec::new();
    let mut buf = [0u8; 8192];
    while Instant::now() < deadline {
        let mut pfd = libc::pollfd {
            fd: master,
            events: libc::POLLIN,
            revents: 0,
        };
        let ready = unsafe { libc::poll(&mut pfd, 1, 200) };
        if ready > 0 {
            let n = unsafe { libc::read(master, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
            if n < 0 {
                // EINTR is a retryable interruption, not end-of-stream; only a
                // real error ends the capture. Treating EINTR as EOF would cut a
                // frame short and could read a false "chrome gone".
                if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                break;
            }
            if n == 0 {
                break; // EOF: the attach client closed the pty.
            }
            out.extend_from_slice(&buf[..n as usize]);
        }
    }
    out
}

/// Nudge the pty window size so the fork's TUI takes a SIGWINCH and redraws the
/// CURRENT screen, then restore it. Two changes so the final size still matches
/// the layout the attach client was given. Best-effort — a failed ioctl just
/// means the following capture may be empty, which the caller treats as "not
/// present".
fn force_repaint(master: RawFd) {
    let nudged = libc::winsize {
        ws_row: 50,
        ws_col: 199,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let normal = libc::winsize {
        ws_row: 50,
        ws_col: 200,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    unsafe {
        libc::ioctl(master, libc::TIOCSWINSZ, &nudged);
    }
    // HOLD the nudged size. The TUI handles SIGWINCH asynchronously and reads
    // the CURRENT size when it gets to it: two back-to-back ioctls left it
    // seeing 200 → 200 — "no change" — and it never repainted. Measured on
    // the real machine 2026-09-12: every tab-bar read after navigation came
    // back empty (→ Unreachable on every phone tap), while the probes that
    // worked slept 150 ms between the two sizes. A stub that reprints on its
    // own cannot show this, so it is documented here, not just tested.
    std::thread::sleep(Duration::from_millis(150));
    unsafe {
        libc::ioctl(master, libc::TIOCSWINSZ, &normal);
    }
}

/// Poll the pty until the selector chrome appears, up to `budget`, returning the
/// ACCUMULATED frames and whether the chrome was seen. The real `claude attach`
/// can take a second or more to connect and paint, so a single short capture
/// races the render; accumulating until the chrome shows tolerates a slow
/// attach. The chrome is scrollback-safe (drawn only while the dialog is live)
/// and a fresh forkpty carries no prior attach's bytes, so this cannot be fooled
/// by history. Returns the instant the chrome appears, so a generous budget
/// never slows the success path — it only bounds the wait for a dialog that will
/// never show. A read of 0 (EOF: attach exited) ends the wait early with
/// whatever was seen; EINTR is retried, not mistaken for EOF.
fn wait_for_chrome(master: RawFd, budget: Duration, also_submit_tab: bool) -> (Vec<u8>, bool) {
    // `also_submit_tab`: the tab-bar-verifying paths also accept a dialog
    // parked on its Submit tab (see `submit_tab_present`); the single-question
    // path must not, since it types on presence alone.
    // A multi-select TAB of the 2.1.346 dialog shows `space to toggle` in
    // place of the select hint; like the Submit tab it counts only for the
    // paths that verify the tab bar before typing.
    //
    // Those paths also keep asking for a fresh repaint while they wait
    // (v0.2.34): a dialog still being painted piecemeal — a phone answer
    // that comes early, attach still connecting — has its hint broken up by
    // cursor moves, and without a full repaint the wait ran out on a dialog
    // that was in plain sight. The single-question path keeps its one nudge.
    let renudge = also_submit_tab.then_some(REPAINT_EVERY);
    wait_for_frame(master, budget, renudge, |acc| {
        dialog_present(acc)
            || (also_submit_tab
                && (submit_tab_present(acc) || rfind(acc, SINGLE_TOGGLE_HINT).is_some()))
    })
}

/// How often a wait for a dialog asks for a fresh full repaint. A dialog painted piecemeal — while the model is still writing it,
/// or while attach is still connecting — has its hint line broken up by
/// cursor moves (`spa·e to toggle`, measured 2026-12-13), and only a full
/// repaint writes it whole.
const REPAINT_EVERY: Duration = Duration::from_secs(1);

/// [`wait_for_chrome`] for any live-dialog signature `hit`. With `renudge`,
/// a fresh full repaint is asked for at that interval for as long as the
/// wait lasts (not only once at the start), and what was captured before it
/// is dropped — the repaint draws the whole screen again.
fn wait_for_frame(
    master: RawFd,
    budget: Duration,
    renudge: Option<Duration>,
    hit: impl Fn(&[u8]) -> bool,
) -> (Vec<u8>, bool) {
    let deadline = Instant::now() + budget;
    let mut acc = Vec::new();
    let mut buf = [0u8; 8192];
    // Nudge one repaint in case the dialog painted before we began draining.
    force_repaint(master);
    let mut nudged_at = Instant::now();
    while Instant::now() < deadline {
        if renudge.is_some_and(|every| nudged_at.elapsed() >= every) {
            acc.clear();
            force_repaint(master);
            nudged_at = Instant::now();
        }
        let mut pfd = libc::pollfd {
            fd: master,
            events: libc::POLLIN,
            revents: 0,
        };
        if unsafe { libc::poll(&mut pfd, 1, 150) } > 0 {
            let n = unsafe { libc::read(master, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
            if n < 0 {
                if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                break;
            }
            if n == 0 {
                break; // EOF: the attach client exited.
            }
            acc.extend_from_slice(&buf[..n as usize]);
            if hit(&acc) {
                return (acc, true);
            }
        }
    }
    let present = hit(&acc);
    (acc, present)
}

/// A diagnostic breadcrumb into the daemon log (`daemon.err.log`), so a
/// real-machine injection failure is TRACEABLE instead of silent — the 0.2.11
/// inject path logged nothing, which is why its failure had to be reverse
/// engineered from the DB and a hand-rolled pty capture. It records only a
/// short session id, byte counts, booleans and the outcome — never the option
/// index (which would leak the answer for a two-option allow/deny), the
/// question, or the option text. A no-op in tests to keep their output clean.
#[cfg(not(test))]
fn ilog(msg: String) {
    eprintln!("tinyctb: {msg}");
}
#[cfg(test)]
fn ilog(_msg: String) {}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn option_number_is_typed_one_based_then_enter() {
        assert_eq!(option_digits(0), b"1".to_vec());
        assert_eq!(option_digits(2), b"3".to_vec());
        assert_eq!(option_keystrokes(0), b"1\r".to_vec());
        assert_eq!(option_keystrokes(2), b"3\r".to_vec());
    }

    #[test]
    fn the_attach_window_runs_claude_attach_on_the_forks_short_id() {
        // `claude attach` takes the SHORT 8-char id, not the full session UUID;
        // and the command is wrapped in `env <POPPED_MARKER>` so the daemon can
        // recognise its OWN popped window for auto-close (0.2.14).
        let argv = attach_window_argv("c8bac5f4-16c1-4392-8366-57b28b1997b6", "claude");
        assert_eq!(
            argv,
            vec![
                "--title",
                "tinyCTB · 后台任务 c8bac5f4 待答",
                "--",
                "env",
                "TINYCTB_ATTACH_POPPED=1",
                "claude",
                "attach",
                "c8bac5f4",
            ]
        );
    }

    #[test]
    fn only_a_marked_window_is_recognised_as_daemon_popped() {
        let marker = POPPED_MARKER.as_bytes();
        // A daemon-popped attach: env has the exact marker entry among others.
        let popped = b"PATH=/usr/bin\0TINYCTB_ATTACH_POPPED=1\0TERM=xterm-256color\0";
        assert!(environ_has_marker(popped, marker));
        // A user-opened attach: no marker → must be left alone.
        let user = b"PATH=/usr/bin\0TERM=xterm-256color\0HOME=/home/charles\0";
        assert!(!environ_has_marker(user, marker));
        // A near-miss value must NOT count (exact entry match, not substring).
        let near = b"TINYCTB_ATTACH_POPPED=10\0X_TINYCTB_ATTACH_POPPED=1\0";
        assert!(!environ_has_marker(near, marker));
    }

    #[test]
    fn only_a_claude_attach_client_matches_for_window_closing() {
        let short = "af4b71cd";
        let claude = &b"/home/charles/.local/bin/claude"[..];
        // The popped viewer's own argv — matches (this is what we SIGTERM).
        assert!(is_attach_client_argv(
            &[claude, b"attach", b"af4b71cd"],
            claude,
            short
        ));
        // The FORK itself runs under bg-pty-host with a long argv — never match.
        assert!(!is_attach_client_argv(
            &[
                &b"claude"[..],
                b"bg-pty-host",
                b"--session-id",
                b"af4b71cd-ff34-406b-838d-90d333625ae0",
            ],
            claude,
            short
        ));
        // A different session's viewer — must not match this fork's id.
        assert!(!is_attach_client_argv(
            &[claude, b"attach", b"deadbeef"],
            claude,
            short
        ));
        // Not the claude binary (e.g. a wrapping shell) — must not match.
        assert!(!is_attach_client_argv(
            &[&b"/usr/bin/bash"[..], b"attach", b"af4b71cd"],
            claude,
            short
        ));
        // A stray `/tmp/notclaude` (basename `notclaude`, NOT `claude`) must
        // NOT match — the false positive a bare `ends_with("claude")` had.
        assert!(!is_attach_client_argv(
            &[&b"/tmp/notclaude"[..], b"attach", b"af4b71cd"],
            claude,
            short
        ));
        // Exec-type wrapper: the daemon resolved `CLAUDE_BIN=/opt/bin/cc`, but
        // that wrapper `exec`s the real claude, so the RUNNING client's argv[0]
        // is `/usr/local/bin/claude` — different from `claude_path`. It must
        // still match, via the `/claude` basename (this is the case my first
        // exact-only fix regressed; Sol round 2).
        assert!(is_attach_client_argv(
            &[&b"/usr/local/bin/claude"[..], b"attach", b"af4b71cd"],
            &b"/opt/bin/cc"[..],
            short
        ));
        // A NATIVE binary literally named `cc` (no wrapper, argv[0] preserved by
        // execve) still matches via the exact-path clause.
        let native_cc = &b"/opt/bin/cc"[..];
        assert!(is_attach_client_argv(
            &[native_cc, b"attach", b"af4b71cd"],
            native_cc,
            short
        ));
        // The common PATH form `exec claude "$@"` leaves a BARE `claude` (no
        // slash) as argv[0]; basename is `claude`, so it matches (Sol round 3).
        assert!(is_attach_client_argv(
            &[&b"claude"[..], b"attach", b"af4b71cd"],
            &b"/opt/bin/cc"[..],
            short
        ));
        // …but a bare `notclaude` (basename `notclaude`) must NOT match.
        assert!(!is_attach_client_argv(
            &[&b"notclaude"[..], b"attach", b"af4b71cd"],
            &b"/opt/bin/cc"[..],
            short
        ));
        // Documented KNOWN LIMIT: a wrapper that `exec`s a RENAMED/versioned real
        // binary (`claude.real`) leaves argv[0] that is neither `claude_path` nor
        // basename `claude`, so its window is NOT closed (a leak, never a
        // mis-kill). Locked in so the residual is explicit, not silently widened.
        assert!(!is_attach_client_argv(
            &[&b"/opt/anthropic/claude.real"[..], b"attach", b"af4b71cd"],
            &b"/opt/bin/cc"[..],
            short
        ));
    }

    #[test]
    fn dialog_presence_is_the_selector_chrome_not_the_option_text() {
        // The selector's own footer hint — present only while the dialog is up.
        let live = b"\x1b[2m Enter to select \xc2\xb7 up/down to navigate \xc2\xb7 Esc \x1b[0m";
        assert!(dialog_present(live));
        // The option label alone is NOT the signal: it also echoes in
        // scrollback, so matching it could not tell a live dialog from history.
        let gone = b"\x1b[2m APPLE  \xe9\xa6\x99\xe8\x95\x89  (the session moved on)\x1b[0m";
        assert!(!dialog_present(gone));
        // A multi-question dialog parked on Submit shows no selector hint, only
        // its Submit item. That is a live dialog ONLY for the tab-bar-verifying
        // paths; the single-question path (digit + Enter on presence alone)
        // must NOT see it as one — the same text can echo in a transcript.
        let parked = b"\x1b[38;2;177;185;249m\xe2\x9d\xaf\x1b[39m 1. Submit answers\x1b[K";
        assert!(!dialog_present(parked));
        assert!(submit_tab_present(parked));
    }

    /// The tab bar is read from REAL frames captured on-machine 2026-09-12
    /// (`claude attach` on a 2-question fork): the bar before anything was
    /// answered, and the bar after both tabs were answered with the Submit tab
    /// current.
    #[test]
    fn the_tab_bar_reads_answered_unanswered_and_current_from_real_frames() {
        // First render: `← [☐ Color] ☐ Size ✔ Submit →`, Color highlighted.
        let fresh = b"\r\x1b[1B\xe2\x86\x90 \x1b[48;2;177;185;249m\x1b[38;2;0;0;0m \xe2\x98\x90 Color \x1b[13G\x1b[39m\x1b[49m\xe2\x98\x90\x1b[15GSize\x1b[21G\xe2\x9c\x94\x1b[23GSubmit\x1b[31G\xe2\x86\x92\r\x1b[2B\x1b[38;2;255;255;255m\x1b[1mMQ1:";
        assert_eq!(
            tab_bar_state(fresh),
            Some(TabBar {
                answered: 0,
                unanswered: 2,
                current: Some("☐ Color".to_string()),
                current_index: Some(0),
            })
        );
        // After two digits: `← ☒ Color ☒ Size [✔ Submit] →`, Submit highlighted.
        let done = b"\r\x1b[1B\x1b[39m\xe2\x86\x90\x1b[4G\xe2\x98\x92\x1b[6GColor\x1b[13G\xe2\x98\x92\x1b[15GSize\x1b[20G\x1b[48;2;177;185;249m\x1b[38;2;0;0;0m \xe2\x9c\x94 Submit \x1b[49m\x1b[38;2;153;153;153m \xe2\x86\x92\r\x1b[1B";
        assert_eq!(
            tab_bar_state(done),
            Some(TabBar {
                answered: 2,
                unanswered: 0,
                current: Some("✔ Submit".to_string()),
                current_index: Some(2),
            })
        );
        // The 256-colour fallback (no COLORTERM, as under the daemon): the
        // highlight is `48;5;n`, and must be read the same way — measured
        // 2026-09-12 when every phone tap found "no current tab".
        let fallback = b"\xe2\x86\x90 \x1b[48;5;147m\x1b[38;5;16m \xe2\x98\x90 Color \x1b[49m\x1b[39m\xe2\x98\x90 Size \xe2\x9c\x94 Submit \xe2\x86\x92";
        assert_eq!(
            tab_bar_state(fallback),
            Some(TabBar {
                answered: 0,
                unanswered: 2,
                current: Some("☐ Color".to_string()),
                current_index: Some(0),
            })
        );
        // A single-question dialog has no tab bar at all.
        assert_eq!(tab_bar_state(b"\x1b[2m Enter to select \x1b[0m"), None);
    }

    /// The stub's `head -c N` writes the captured keys only once it has N
    /// bytes OR the pty closes — which happens asynchronously after the
    /// injector returns. Wait (briefly) for the file to reach `want` bytes.
    pub(crate) fn read_keys(capture: &std::path::Path, want: usize) -> Vec<u8> {
        for _ in 0..100 {
            let keys = std::fs::read(capture).unwrap_or_default();
            if keys.len() >= want {
                return keys;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        std::fs::read(capture).unwrap_or_default()
    }

    /// A tab-bar frame for the stubs below: the selector chrome plus a
    /// 2-tab bar whose CURRENT tab is `current` (painted with the highlight).
    fn two_tab_frame(current: &str) -> String {
        format!(
            "Enter to select \u{2190} \u{2610} Color \x1b[48;2;177;185;249m\x1b[38;2;0;0;0m {current} \x1b[49m\x1b[39m\u{2714} Submit \u{2192}"
        )
    }

    /// A tab of a multi-question dialog: the injector RESETS to the first tab
    /// (`←`×total — the bar clamps there), walks `→`×seq to ours, sees it is
    /// still unanswered (`☐`), and types the digit ONLY — no Enter, the dialog
    /// moves on by itself. Here the (static) bar still shows unanswered tabs
    /// afterwards, so nothing is submitted.
    #[test]
    fn a_multi_question_tab_is_navigated_to_and_gets_only_the_digit() {
        let _guard = crate::state::test_env_lock();
        let dir = std::env::temp_dir().join(format!("tinyctb-multitab-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let capture = dir.join("keys.bin");
        let frame = two_tab_frame("\u{2610} Size");
        let stub = live_attach_stub(&dir, &frame, &frame, &capture, 10);
        std::env::set_var("TINYCTB_TEST_ATTACH", &stub);
        let outcome = inject_option_timed_multi(
            "sess-x",
            1,
            true,
            Duration::from_millis(400),
            Duration::from_millis(120),
            Duration::from_millis(120),
            Some(MultiTab { seq: 1, total: 2 }),
            || true,
        )
        .expect("inject");
        std::env::remove_var("TINYCTB_TEST_ATTACH");
        assert_eq!(outcome, InjectOutcome::Delivered);
        // ← ← (reset, clamps) → (to tab 1) then the digit for option index 1.
        assert_eq!(read_keys(&capture, 10), b"\x1b[D\x1b[D\x1b[C2".to_vec());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A stub `claude attach` whose screen changes as keys arrive: it shows
    /// `stages[0].0` until `stages[0].1` bytes were read, then `stages[1].0`,
    /// and so on; every byte read is appended to `capture`.
    pub(crate) fn staged_attach_stub(
        dir: &std::path::Path,
        stages: &[(String, usize)],
        capture: &std::path::Path,
    ) -> PathBuf {
        use std::os::unix::fs::PermissionsExt as _;
        let frame = dir.join("frame.txt");
        let mut script = format!(
            "#!/bin/sh\nstty raw -echo 2>/dev/null\n: > '{cap}'\n( while true; do cat '{frame}' 2>/dev/null; sleep 0.03; done ) &\nprinter=$!\n",
            cap = capture.display(),
            frame = frame.display()
        );
        for (n, (screen, bytes)) in stages.iter().enumerate() {
            let file = dir.join(format!("stage{n}.txt"));
            std::fs::write(&file, screen).expect("stage");
            script.push_str(&format!("cp '{}' '{}'\n", file.display(), frame.display()));
            if *bytes > 0 {
                script.push_str(&format!(
                    "head -c {bytes} >> '{}' 2>/dev/null\n",
                    capture.display()
                ));
            }
        }
        script.push_str("sleep 3\nkill \"$printer\" 2>/dev/null\n");
        let stub = dir.join("attach-staged.sh");
        std::fs::write(&stub, script).expect("write stub");
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        stub
    }

    /// A multi-select tab's screen: the bar (tab 2 of 2 current) and three
    /// option lines drawn the way a forced repaint draws them (Sol r4).
    fn checkbox_frame(tab: &str, ticked: &[usize]) -> String {
        let mut frame = two_tab_frame(tab);
        for i in 0..3 {
            let mark = if ticked.contains(&i) {
                "\x1b[38;2;78;186;101m[\u{2714}]".to_string()
            } else {
                "\x1b[39m[\x1b[8G]".to_string()
            };
            frame.push_str(&format!(
                "\r\x1b[2C\x1b[1B{}.\x1b[6G{mark}\x1b[10GOpt{i}",
                i + 1
            ));
        }
        frame
    }

    /// The ticked-box parser on REAL repaint bytes (Claude Code 2.1.330):
    /// option 1 and 3 ticked, option 2 clear.
    #[test]
    fn checked_boxes_reads_a_real_repaint() {
        let frame = b"\xe2\x86\x90 \xe2\x98\x92 Q1 \x1b[38;2;177;185;249m\xe2\x9d\xaf\x1b[3G\x1b[38;2;153;153;153m1.\x1b[6G\x1b[38;2;78;186;101m[\xe2\x9c\x94]\x1b[10G\x1b[38;2;177;185;249mCheese\r\x1b[9C\x1b[1B\x1b[38;2;153;153;153mCheese topping\r\x1b[2C\x1b[1B2.\x1b[6G\x1b[39m[\x1b[8G]\x1b[10GHam\r\x1b[9C\x1b[1B\x1b[38;2;153;153;153mHam topping\r\x1b[2C\x1b[1B3.\x1b[6G\x1b[38;2;78;186;101m[\xe2\x9c\x94]\x1b[10G\x1b[39mOlives\r";
        assert_eq!(checked_boxes(frame), Some([0, 2].into_iter().collect()));
        assert_eq!(checked_boxes(b"\xe2\x86\x90 no boxes here"), None);
        // Description text that LOOKS like a clear box 2 cannot override the
        // real ticked box 2 drawn before it (Sol r5).
        let mut spoof = frame.to_vec();
        spoof.extend_from_slice(b"\x1b[10GOlives topping 2.[] 2. [ ]\r");
        assert_eq!(checked_boxes(&spoof), Some([0, 2].into_iter().collect()));
        assert_eq!(
            checked_boxes(checkbox_frame("\u{2610} Size", &[]).as_bytes()),
            Some(Default::default())
        );
        // Sol r16: an `←` in an option's text is not the bar — the boxes
        // drawn before it still count.
        let mut arrow = frame.to_vec();
        arrow.extend_from_slice("\x1b[10G\u{2190} 返回上一级\r".as_bytes());
        assert_eq!(checked_boxes(&arrow), Some([0, 2].into_iter().collect()));
        let tabs = checkbox_frame("\u{2610} Size", &[1]) + "\x1b[10G\u{2190} back";
        assert_eq!(
            checked_boxes(tabs.as_bytes()),
            Some([1].into_iter().collect())
        );
        assert!(tab_bar_state(tabs.as_bytes()).is_some());
    }

    /// v0.2.20: a fork's MULTI-SELECT tab — from a verified clear tab, one
    /// toggle per ticked box, each confirmed on screen before the next.
    #[test]
    fn a_multi_select_tab_gets_one_verified_toggle_per_ticked_box() {
        let _guard = crate::state::test_env_lock();
        let dir = std::env::temp_dir().join(format!("tinyctb-multisel-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let capture = dir.join("keys.bin");
        let stub = staged_attach_stub(
            &dir,
            &[
                (checkbox_frame("\u{2610} Size", &[]), 10), // ←←→ + "1"
                (checkbox_frame("\u{2612} Size", &[0]), 1), // "3"
                (checkbox_frame("\u{2612} Size", &[0, 2]), 0),
            ],
            &capture,
        );
        std::env::set_var("TINYCTB_TEST_ATTACH", &stub);
        let outcome = inject_tab_digits(
            "sess-x",
            &[0, 2],
            Some(3),
            true,
            Duration::from_millis(400),
            Duration::from_millis(120),
            Duration::from_millis(120),
            Some(MultiTab { seq: 1, total: 2 }),
            || true,
        )
        .expect("inject");
        std::env::remove_var("TINYCTB_TEST_ATTACH");
        assert_eq!(outcome, InjectOutcome::Delivered);
        assert_eq!(read_keys(&capture, 11), b"\x1b[D\x1b[D\x1b[C13".to_vec());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Sol r4: the keyboard flipped a box between our toggles (the screen
    /// shows a set we did not type) — stop before the next toggle,
    /// `PartlyTyped`.
    #[test]
    fn a_multi_select_tab_stops_when_the_screen_disagrees() {
        let _guard = crate::state::test_env_lock();
        let dir = std::env::temp_dir().join(format!("tinyctb-multiflip-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let capture = dir.join("keys.bin");
        let stub = staged_attach_stub(
            &dir,
            &[
                (checkbox_frame("\u{2610} Size", &[]), 10),
                // After our "1": the PC also ticked option 3.
                (checkbox_frame("\u{2612} Size", &[0, 2]), 0),
            ],
            &capture,
        );
        std::env::set_var("TINYCTB_TEST_ATTACH", &stub);
        let outcome = inject_tab_digits(
            "sess-x",
            &[0, 2],
            Some(3),
            true,
            Duration::from_millis(400),
            Duration::from_millis(120),
            Duration::from_millis(120),
            Some(MultiTab { seq: 1, total: 2 }),
            || true,
        )
        .expect("inject");
        std::env::remove_var("TINYCTB_TEST_ATTACH");
        assert_eq!(outcome, InjectOutcome::PartlyTyped);
        assert_eq!(
            read_keys(&capture, 10),
            b"\x1b[D\x1b[D\x1b[C1".to_vec(),
            "never the second toggle"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A box already ticked at the keyboard: not a clean slate, nothing typed.
    #[test]
    fn a_multi_select_tab_with_a_ticked_box_gets_no_toggle() {
        let _guard = crate::state::test_env_lock();
        let dir = std::env::temp_dir().join(format!("tinyctb-multipre-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let capture = dir.join("keys.bin");
        let stub = staged_attach_stub(
            &dir,
            &[(checkbox_frame("\u{2610} Size", &[1]), 9)],
            &capture,
        );
        std::env::set_var("TINYCTB_TEST_ATTACH", &stub);
        let outcome = inject_tab_digits(
            "sess-x",
            &[0, 2],
            Some(3),
            true,
            Duration::from_millis(400),
            Duration::from_millis(120),
            Duration::from_millis(120),
            Some(MultiTab { seq: 1, total: 2 }),
            || true,
        )
        .expect("inject");
        std::env::remove_var("TINYCTB_TEST_ATTACH");
        assert_eq!(outcome, InjectOutcome::Unreachable);
        assert_eq!(read_keys(&capture, 9), b"\x1b[D\x1b[D\x1b[C".to_vec());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// v0.2.20 (Astra r3): authorization is re-checked between toggles; if
    /// it is lost after the first, no further digit goes out and the outcome
    /// is `PartlyTyped` (the batch goes to the PC).
    #[test]
    fn a_multi_select_tab_stops_between_toggles_when_revoked() {
        let _guard = crate::state::test_env_lock();
        let dir = std::env::temp_dir().join(format!("tinyctb-multirev-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let capture = dir.join("keys.bin");
        let stub = staged_attach_stub(
            &dir,
            &[
                (checkbox_frame("\u{2610} Size", &[]), 10),
                (checkbox_frame("\u{2612} Size", &[0]), 0),
            ],
            &capture,
        );
        std::env::set_var("TINYCTB_TEST_ATTACH", &stub);
        let calls = std::cell::Cell::new(0u32);
        let outcome = inject_tab_digits(
            "sess-x",
            &[0, 2],
            Some(3),
            true,
            Duration::from_millis(400),
            Duration::from_millis(120),
            Duration::from_millis(120),
            Some(MultiTab { seq: 1, total: 2 }),
            || {
                calls.set(calls.get() + 1);
                // #1 dialog up, #2-#4 before each navigation arrow (←←→), #5
                // after navigation, #6 right before the first toggle; #7,
                // between the toggles, fails.
                calls.get() <= 6
            },
        )
        .expect("inject");
        std::env::remove_var("TINYCTB_TEST_ATTACH");
        assert_eq!(outcome, InjectOutcome::PartlyTyped);
        assert_eq!(read_keys(&capture, 10), b"\x1b[D\x1b[D\x1b[C1".to_vec());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// The same tab, but a person at the keyboard ALREADY answered it (the
    /// bar paints it `☒`): typing our digit would land on the NEXT tab and
    /// answer the wrong question, so only the navigation keys are sent, no
    /// digit, and the outcome is `Unreachable` (retryable; the hook records
    /// what the fork actually took).
    #[test]
    fn an_already_answered_tab_gets_no_digit() {
        let _guard = crate::state::test_env_lock();
        let dir = std::env::temp_dir().join(format!("tinyctb-tabdone-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let capture = dir.join("keys.bin");
        let frame = two_tab_frame("\u{2612} Size");
        // Exactly the 9 navigation bytes are expected; the stub's `head -c`
        // only writes its capture once it has that many (a 10th byte — the
        // digit — must never come, which the code guarantees structurally by
        // returning before the digit write).
        let stub = live_attach_stub(&dir, &frame, &frame, &capture, 9);
        std::env::set_var("TINYCTB_TEST_ATTACH", &stub);
        let outcome = inject_option_timed_multi(
            "sess-x",
            1,
            true,
            Duration::from_millis(400),
            Duration::from_millis(120),
            Duration::from_millis(120),
            Some(MultiTab { seq: 1, total: 2 }),
            || true,
        )
        .expect("inject");
        std::env::remove_var("TINYCTB_TEST_ATTACH");
        assert_eq!(outcome, InjectOutcome::Unreachable);
        assert_eq!(
            read_keys(&capture, 9),
            b"\x1b[D\x1b[D\x1b[C".to_vec(),
            "navigation only — never the digit"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// The bar's highlighted tab is unanswered (`☐`) but sits at the WRONG
    /// position — someone at the keyboard moved the tabs during our
    /// navigation. `☐` alone would accept it; the position check must not:
    /// navigation only, no digit, `Unreachable`.
    #[test]
    fn a_tab_at_the_wrong_position_gets_no_digit() {
        let _guard = crate::state::test_env_lock();
        let dir = std::env::temp_dir().join(format!("tinyctb-tabpos-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let capture = dir.join("keys.bin");
        // Highlight on tab 0 (`☐ Color`) while we are answering tab 1.
        let frame = "Enter to select \u{2190} \x1b[48;2;177;185;249m\x1b[38;2;0;0;0m \u{2610} Color \x1b[49m\x1b[39m \u{2610} Size \u{2714} Submit \u{2192}";
        let stub = live_attach_stub(&dir, frame, frame, &capture, 9);
        std::env::set_var("TINYCTB_TEST_ATTACH", &stub);
        let outcome = inject_option_timed_multi(
            "sess-x",
            1,
            true,
            Duration::from_millis(400),
            Duration::from_millis(120),
            Duration::from_millis(120),
            Some(MultiTab { seq: 1, total: 2 }),
            || true,
        )
        .expect("inject");
        std::env::remove_var("TINYCTB_TEST_ATTACH");
        assert_eq!(outcome, InjectOutcome::Unreachable);
        assert_eq!(
            read_keys(&capture, 9),
            b"\x1b[D\x1b[D\x1b[C".to_vec(),
            "wrong position: navigation only, never the digit"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Every tab is already answered and the dialog is parked on Submit (a
    /// person finished at the keyboard, or an earlier auto-submit could not
    /// read the bar): a tap on any tab submits instead of navigating — `→`
    /// onto Submit, the bar CONFIRMS Submit is current, then Enter. Nothing
    /// else is typed.
    #[test]
    fn a_fully_answered_dialog_is_submitted_on_the_next_tap() {
        let _guard = crate::state::test_env_lock();
        let dir = std::env::temp_dir().join(format!("tinyctb-tabsubmit-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let capture = dir.join("keys.bin");
        let frame = "Enter to select \u{2190} \u{2612} Color \u{2612} Size \x1b[48;2;177;185;249m\x1b[38;2;0;0;0m \u{2714} Submit \x1b[49m\x1b[39m \u{2192}";
        // `→`×2 (onto Submit) then Enter: 7 bytes, and the stub writes only
        // once it has them all.
        let stub = live_attach_stub(&dir, frame, frame, &capture, 7);
        std::env::set_var("TINYCTB_TEST_ATTACH", &stub);
        let outcome = inject_option_timed_multi(
            "sess-x",
            0,
            true,
            Duration::from_millis(400),
            Duration::from_millis(120),
            Duration::from_millis(120),
            Some(MultiTab { seq: 0, total: 2 }),
            || true,
        )
        .expect("inject");
        std::env::remove_var("TINYCTB_TEST_ATTACH");
        assert_eq!(outcome, InjectOutcome::Delivered);
        assert_eq!(
            read_keys(&capture, 7),
            b"\x1b[C\x1b[C\r".to_vec(),
            "walk onto Submit, confirm, Enter — no digit"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Submit-only recovery (a tap on a delivered tab of a batch parked on
    /// Submit — its footer no longer shows the selector hint, only the Submit
    /// item): the bar shows all `total` tabs answered, so the injector walks
    /// onto Submit and presses Enter. Nothing else is typed.
    #[test]
    fn submit_only_recovery_presses_enter_on_a_fully_answered_dialog() {
        let _guard = crate::state::test_env_lock();
        let dir = std::env::temp_dir().join(format!("tinyctb-subonly-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let capture = dir.join("keys.bin");
        // Parked on Submit: no "Enter to select", but "1. Submit answers".
        let frame = "\u{2190} \u{2612} Color \u{2612} Size \x1b[48;2;177;185;249m\x1b[38;2;0;0;0m \u{2714} Submit \x1b[49m\x1b[39m \u{2192}\n\u{276f} 1. Submit answers";
        let stub = live_attach_stub(&dir, frame, frame, &capture, 7);
        std::env::set_var("TINYCTB_TEST_ATTACH", &stub);
        let outcome = inject_submit_only("sess-x", 2, || true).expect("submit-only");
        std::env::remove_var("TINYCTB_TEST_ATTACH");
        assert_eq!(outcome, InjectOutcome::Delivered);
        assert_eq!(read_keys(&capture, 7), b"\x1b[C\x1b[C\r".to_vec());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// The bar is all-answered but is NOT ours — three tabs where our batch
    /// has two: neither the submit-only recovery nor `submit_batch` may press
    /// Enter on it. Nothing is typed at all.
    #[test]
    fn submit_is_withheld_for_a_dialog_that_is_not_ours() {
        let _guard = crate::state::test_env_lock();
        let dir = std::env::temp_dir().join(format!("tinyctb-notours-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let capture = dir.join("keys.bin");
        let frame = "\u{2190} \u{2612} A \u{2612} B \u{2612} C \x1b[48;2;177;185;249m\x1b[38;2;0;0;0m \u{2714} Submit \x1b[49m\x1b[39m \u{2192}\n\u{276f} 1. Submit answers";
        let stub = live_attach_stub(&dir, frame, frame, &capture, 1);
        std::env::set_var("TINYCTB_TEST_ATTACH", &stub);
        let outcome = inject_submit_only("sess-x", 2, || true).expect("submit-only");
        std::env::remove_var("TINYCTB_TEST_ATTACH");
        assert_eq!(outcome, InjectOutcome::Unreachable);
        assert!(
            read_keys(&capture, 1).is_empty(),
            "a three-tab dialog is not our two-tab batch: nothing typed"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// `submit_batch`'s OWN final authorization check: the bar is a valid,
    /// same-sized, all-answered Submit bar (so every structural check passes),
    /// but authorization is revoked right before Enter — the second call to
    /// the closure, after `inject_submit_only`'s first. The walk onto Submit
    /// happens, Enter does not, and the outcome is `SubmitPending`.
    ///
    /// The stub's `head -c N` exits (and flushes) once it has N bytes, so ONE
    /// run cannot prove both halves. Two runs do: with N = 6 the capture is
    /// exactly the two arrows (the walk happened); with N = 7 a seventh byte —
    /// Enter — would COMPLETE the capture, so a capture that is at most the
    /// walk proves no Enter was ever sent.
    #[test]
    fn a_revoked_batch_gets_no_enter_even_on_its_own_submit_tab() {
        let _guard = crate::state::test_env_lock();
        let frame = "\u{2190} \u{2612} Color \u{2612} Size \x1b[48;2;177;185;249m\x1b[38;2;0;0;0m \u{2714} Submit \x1b[49m\x1b[39m \u{2192}\n\u{276f} 1. Submit answers";
        let run = |tag: &str, keys: usize| {
            let dir =
                std::env::temp_dir().join(format!("tinyctb-revoked-{tag}-{}", std::process::id()));
            std::fs::create_dir_all(&dir).expect("dir");
            let capture = dir.join("keys.bin");
            let stub = live_attach_stub(&dir, frame, frame, &capture, keys);
            std::env::set_var("TINYCTB_TEST_ATTACH", &stub);
            let calls = std::cell::Cell::new(0u32);
            // Entry check and the two arrow checks pass; the re-check right
            // before Enter (call 4) is revoked.
            let authorized_once = || {
                calls.set(calls.get() + 1);
                calls.get() <= 3
            };
            let outcome = inject_submit_only("sess-x", 2, authorized_once).expect("submit-only");
            std::env::remove_var("TINYCTB_TEST_ATTACH");
            let bytes = read_keys(&capture, keys);
            std::fs::remove_dir_all(&dir).ok();
            (outcome, calls.get(), bytes)
        };
        // Run 1 — N = 6: the walk onto Submit is exactly two right arrows.
        let (outcome, calls, bytes) = run("walk", 6);
        assert_eq!(outcome, InjectOutcome::SubmitPending);
        assert_eq!(
            calls, 4,
            "on entry, before each arrow, and right before Enter"
        );
        assert_eq!(bytes, b"\x1b[C\x1b[C".to_vec(), "walked onto Submit");
        // Run 2 — N = 7: a seventh byte (Enter) would complete the capture.
        // `head` buffers its output, so what lands depends on how it ends: an
        // EOF when attach is torn down flushes the walk (6 bytes, as on CI);
        // a signal drops it (empty). Either way, never a 7th byte.
        let (outcome, calls, bytes) = run("noenter", 7);
        assert_eq!(outcome, InjectOutcome::SubmitPending);
        assert_eq!(calls, 4);
        assert!(
            bytes.is_empty() || bytes == b"\x1b[C\x1b[C".to_vec(),
            "a 7th byte (Enter) was sent: {bytes:?}"
        );
    }

    /// A stub `claude attach` that keeps a background printer redrawing `prints`
    /// (as a live TUI does) UNTIL it is answered, captures the first `keys`
    /// bytes typed at it, then redraws `after` — the fork's NEXT state once the
    /// dialog closed. Pass `after` empty to model attach dying without redrawing
    /// (an EMPTY post-Enter frame, which must NOT count as a successful close).
    /// (A SIGWINCH trap is unreliable while a foreground command blocks, so the
    /// redraw is timer-driven; `force_repaint` is still exercised — it just is
    /// not what makes the chrome appear here.) Raw mode so the CR is not mangled.
    fn live_attach_stub(
        dir: &std::path::Path,
        prints: &str,
        after: &str,
        capture: &std::path::Path,
        keys: usize,
    ) -> PathBuf {
        use std::os::unix::fs::PermissionsExt as _;
        let stub = dir.join("attach-stub.sh");
        let done = dir.join("answered.flag");
        std::fs::write(
            &stub,
            format!(
                "#!/bin/sh\nstty raw -echo 2>/dev/null\n( while true; do if [ -f '{done}' ]; then printf '%s' '{after}'; else printf '%s' '{prints}'; fi; sleep 0.03; done ) &\nprinter=$!\nhead -c {keys} > '{capture}' 2>/dev/null\n: > '{done}'\nsleep 0.4\nkill \"$printer\" 2>/dev/null\n",
                done = done.display(),
                capture = capture.display()
            ),
        )
        .expect("write stub");
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        stub
    }

    /// A stub `claude attach` that renders NOTHING and exits — attach failed to
    /// bring up a screen at all.
    fn dead_attach_stub(dir: &std::path::Path) -> PathBuf {
        use std::os::unix::fs::PermissionsExt as _;
        let stub = dir.join("attach-dead.sh");
        std::fs::write(&stub, "#!/bin/sh\nexit 0\n").expect("write stub");
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        stub
    }

    /// End to end against a stub: the selector chrome appears, and the number for
    /// option index 2 ("3") + Enter are typed into the live dialog — so the
    /// outcome is `Delivered`. The inject side no longer scrapes the screen to
    /// judge whether the fork "took" it (the PostToolUse hook records the fork's
    /// own result); `Delivered` means only "the keys were put in front of a live
    /// dialog", so `after` here is irrelevant.
    #[test]
    fn a_present_dialog_gets_the_option_number() {
        let _guard = crate::state::test_env_lock();
        let dir = std::env::temp_dir().join(format!("tinyctb-inject-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let capture = dir.join("keys.bin");
        let stub = live_attach_stub(&dir, "Enter to select", "continuing…", &capture, 2);
        std::env::set_var("TINYCTB_TEST_ATTACH", &stub);
        let outcome = inject_option_timed(
            "sess-x",
            2,
            true,
            Duration::from_millis(400),
            Duration::from_millis(250),
            Duration::from_millis(250),
            || true,
        )
        .expect("inject");
        std::env::remove_var("TINYCTB_TEST_ATTACH");
        assert_eq!(outcome, InjectOutcome::Delivered);
        let got = std::fs::read(&capture).unwrap_or_default();
        assert!(got.starts_with(&option_digits(2)), "stub received {got:?}");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// The dialog is up, but by the time it renders THIS question is no longer
    /// the fork's open one (it was answered and the fork moved on, so the gate
    /// settled the row): `still_authorized()` returns false, so NOTHING is typed
    /// and the outcome is `Unreachable`. This is the question-instance identity
    /// the generic chrome cannot give — it stops a stale button, whose injection
    /// is already in flight, from driving a LATER question's dialog.
    #[test]
    fn a_superseded_question_is_not_driven() {
        let _guard = crate::state::test_env_lock();
        let dir = std::env::temp_dir().join(format!("tinyctb-superseded-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let capture = dir.join("keys.bin");
        // The selector chrome is present the whole time (a live dialog is up)...
        let stub = live_attach_stub(&dir, "Enter to select", "Enter to select", &capture, 1);
        std::env::set_var("TINYCTB_TEST_ATTACH", &stub);
        // ...but the row is no longer authorized (answered/superseded/settled).
        let outcome = inject_option_timed(
            "sess-x",
            0,
            true,
            Duration::from_millis(400),
            Duration::from_millis(200),
            Duration::from_millis(200),
            || false,
        )
        .expect("inject");
        std::env::remove_var("TINYCTB_TEST_ATTACH");
        assert_eq!(outcome, InjectOutcome::Unreachable);
        assert!(
            std::fs::read(&capture).unwrap_or_default().is_empty(),
            "nothing typed once the question is no longer authorized"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A real screen is up but it is NOT the selector (answered at the keyboard,
    /// still connecting, or errored — the pty cannot tell): nothing is typed and
    /// the outcome is `Unreachable`, never a claimed local answer.
    #[test]
    fn a_non_selector_screen_is_unreachable() {
        let _guard = crate::state::test_env_lock();
        let dir = std::env::temp_dir().join(format!("tinyctb-gone-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let capture = dir.join("keys.bin");
        let stub = live_attach_stub(&dir, "the session is busy elsewhere", "gone", &capture, 2);
        std::env::set_var("TINYCTB_TEST_ATTACH", &stub);
        let outcome = inject_option_timed(
            "sess-x",
            1,
            true,
            Duration::from_millis(400),
            Duration::from_millis(200),
            Duration::from_millis(200),
            || true,
        )
        .expect("inject");
        std::env::remove_var("TINYCTB_TEST_ATTACH");
        assert_eq!(outcome, InjectOutcome::Unreachable);
        assert!(
            std::fs::read(&capture).unwrap_or_default().is_empty(),
            "no keystrokes to a non-selector screen"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// An attach that never renders a screen is `Unreachable` — a connection
    /// failure must not be reported as a person answering locally.
    #[test]
    fn an_attach_that_never_renders_is_unreachable() {
        let _guard = crate::state::test_env_lock();
        let dir = std::env::temp_dir().join(format!("tinyctb-dead-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let stub = dead_attach_stub(&dir);
        std::env::set_var("TINYCTB_TEST_ATTACH", &stub);
        let outcome = inject_option_timed(
            "sess-x",
            0,
            true,
            Duration::from_millis(400),
            Duration::from_millis(100),
            Duration::from_millis(100),
            || true,
        )
        .expect("inject");
        std::env::remove_var("TINYCTB_TEST_ATTACH");
        assert_eq!(outcome, InjectOutcome::Unreachable);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// v0.2.17/v0.2.19: the interactive XTEST inject is fenced by the row at
    /// every step, and finds its window ONLY through the title mark it wrote
    /// to the session's own pts — popped again on every path after the push.
    /// v0.2.20: an interactive batch's one typing pass — reset to the first
    /// tab, a digit per answered tab (it moves on by itself), `→` over every
    /// tab the phone left alone, one `→` onto Submit; never a Return.
    #[test]
    fn batch_key_tokens_skip_unanswered_tabs_and_end_on_submit() {
        use TabPick::{Multi, Single, Skip};
        let tokens = |total, picks: &[TabPick]| batch_key_tokens(total, picks).map(|t| t.join(","));
        assert_eq!(
            tokens(3, &[Single(0), Skip, Single(1)]).as_deref(),
            Some("L,L,L,1,R,2,R")
        );
        assert_eq!(tokens(2, &[Skip, Single(3)]).as_deref(), Some("L,L,R,4,R"));
        // A short picks list reads as unanswered tabs.
        assert_eq!(tokens(2, &[Single(0)]).as_deref(), Some("L,L,1,R,R"));
        // A multi-select tab: one toggle per checked box, then `→`.
        assert_eq!(
            tokens(2, &[Multi(vec![0, 2]), Single(1)]).as_deref(),
            Some("L,L,1,3,R,2,R")
        );
        // Nothing checked reads as skipped.
        assert_eq!(
            tokens(2, &[Multi(vec![]), Skip]).as_deref(),
            Some("L,L,R,R,R")
        );
        // Two digits would spill into the next tab: refused outright.
        assert_eq!(tokens(2, &[Single(9), Skip]), None);
    }

    /// v0.2.20: the keys step's deadline grows with its key count, so the
    /// longest batch (4 tabs × 8 ticks ≈ 41 keys at ~0.3s) is never killed
    /// mid-pass for being long.
    #[test]
    fn the_keys_budget_covers_the_longest_batch() {
        let tokens = batch_key_tokens(4, &vec![TabPick::Multi((0..8).collect()); 4])
            .expect("tokens")
            .join(",");
        assert_eq!(tokens.split(',').count(), 41);
        let budget = batch_typing_budget(tokens.split(',').count());
        assert!(
            budget >= Duration::from_millis(41 * 300 + 2_000),
            "{budget:?}"
        );
    }

    /// v0.2.20: the batch pass is fenced like a single answer — mark, focus,
    /// re-check, claim, ONE keys step, re-check, Return, pop — and a refused
    /// keys step releases the claim and types nothing more.
    #[test]
    fn xtest_batch_pass_is_fenced_and_submits_once() {
        let _guard = crate::state::test_env_lock();
        let steps = || XTEST_STEPS.with(|s| std::mem::take(&mut *s.borrow_mut()));
        let released = std::cell::Cell::new(0u32);
        let pc_keys = std::cell::Cell::new(0u32);
        let terminal = crate::claude::SessionTerminal {
            pid: 4242,
            start: "777".to_string(),
            tty: std::path::PathBuf::from("/dev/pts/99"),
        };
        let run = |claim: bool, ours: bool| {
            inject_batch_via_xtest(
                "sess-xtest",
                &terminal,
                3,
                &[TabPick::Single(1), TabPick::Skip, TabPick::Single(0)],
                &XtestGates {
                    still_open: &|| true,
                    claim: &|| claim,
                    still_ours: &|| ours,
                    release: &|| released.set(released.get() + 1),
                },
                &|| pc_keys.set(pc_keys.get() + 1),
            )
        };
        const FOCUS: &str = "focus 44377815 tinyctb-mark";
        const KEYS: &str = "batch 44377815 tinyctb-mark L,L,L,2,R,1,R";
        const ENTER: &str = "enter 44377815 tinyctb-mark";
        let marked = |tail: &[&str]| {
            let mut all = vec!["push", "set", "find tinyctb-mark"];
            all.extend_from_slice(tail);
            all.push("pop");
            all.into_iter().map(str::to_string).collect::<Vec<_>>()
        };
        std::env::set_var("TINYCTB_TEST_XTEST", "delivered");
        let _ = steps();
        assert_eq!(run(true, true), InjectOutcome::Delivered);
        assert_eq!(steps(), marked(&[FOCUS, KEYS, ENTER]));
        // Lost the claim (asked only once the helper is listening): nothing.
        assert_eq!(run(false, true), InjectOutcome::Unreachable);
        assert_eq!(steps(), marked(&[FOCUS]));
        assert_eq!(released.get(), 0, "no claim, nothing to release");
        // The re-check failed (settled at the PC, or an unreadable row): no
        // Return; the caller reads the rows to say which.
        assert_eq!(run(true, false), InjectOutcome::SubmitPending);
        assert_eq!(steps(), marked(&[FOCUS, KEYS]));
        // The helper refused before `ready` (focus/mark/no XInput2): no claim.
        std::env::set_var("TINYCTB_TEST_XTEST", "batch");
        assert_eq!(run(true, true), InjectOutcome::Unreachable);
        assert_eq!(released.get(), 0);
        let _ = steps();
        // Stopped before the first key (a PC key right after `go`): the
        // claim is given back.
        std::env::set_var("TINYCTB_TEST_XTEST", "batch-stop");
        assert_eq!(run(true, true), InjectOutcome::Unreachable);
        assert_eq!(released.get(), 1);
        let _ = steps();
        // Cut short after keys may be in (an error, focus lost, a timeout):
        // kept claimed, not submitted, and the PC's (电脑优先, Sol r9).
        std::env::set_var("TINYCTB_TEST_XTEST", "batch-partial");
        assert_eq!(run(true, true), InjectOutcome::SubmitPending);
        assert_eq!(released.get(), 1, "a possibly-typed pass is never released");
        assert_eq!(steps(), marked(&[FOCUS]));
        std::env::set_var("TINYCTB_TEST_XTEST", "batch-timeout");
        assert_eq!(run(true, true), InjectOutcome::SubmitPending);
        assert_eq!(steps(), marked(&[FOCUS, "release 123456789"]));
        // The Return refused (focus / mark gone at that moment).
        std::env::set_var("TINYCTB_TEST_XTEST", "enter");
        assert_eq!(run(true, true), InjectOutcome::SubmitPending);
        assert_eq!(steps(), marked(&[FOCUS, KEYS]));
        assert_eq!(
            pc_keys.get(),
            3,
            "partial, timeout and a refused Return are the PC's"
        );
        // A PHYSICAL key seen by the helper (电脑优先) is reported to the
        // caller: before any key the claim goes back; after, it is kept.
        std::env::set_var("TINYCTB_TEST_XTEST", "batch-pc");
        assert_eq!(run(true, true), InjectOutcome::Unreachable);
        assert_eq!((pc_keys.get(), released.get()), (4, 2));
        std::env::set_var("TINYCTB_TEST_XTEST", "batch-pc-typed");
        assert_eq!(run(true, true), InjectOutcome::SubmitPending);
        assert_eq!((pc_keys.get(), released.get()), (5, 2));
        // No fence could be put up: nothing typed, reported as the PC's.
        std::env::set_var("TINYCTB_TEST_XTEST", "batch-nofence");
        assert_eq!(run(true, true), InjectOutcome::Unreachable);
        assert_eq!((pc_keys.get(), released.get()), (6, 2));
        let _ = steps();
        std::env::remove_var("TINYCTB_TEST_XTEST");
    }

    #[test]
    fn xtest_inject_is_fenced_by_the_row_at_every_step() {
        let _guard = crate::state::test_env_lock();
        let steps = || XTEST_STEPS.with(|s| std::mem::take(&mut *s.borrow_mut()));
        let released = std::cell::Cell::new(0u32);
        let terminal = crate::claude::SessionTerminal {
            pid: 4242,
            start: "777".to_string(),
            tty: std::path::PathBuf::from("/dev/pts/99"),
        };
        let run = |open: &dyn Fn() -> bool, claim: bool, ours: bool| {
            inject_option_via_xtest(
                "sess-xtest",
                &terminal,
                2,
                &XtestGates {
                    still_open: open,
                    claim: &|| claim,
                    still_ours: &|| ours,
                    release: &|| released.set(released.get() + 1),
                },
            )
        };
        let marked = |tail: &[&str]| {
            let mut all = vec!["push", "set", "find tinyctb-mark"];
            all.extend_from_slice(tail);
            all.push("pop");
            all.into_iter().map(str::to_string).collect::<Vec<_>>()
        };
        const FOCUS: &str = "focus 44377815 tinyctb-mark";
        const DIGIT: &str = "digits 44377815 tinyctb-mark 3";
        const ENTER: &str = "enter 44377815 tinyctb-mark";
        std::env::set_var("TINYCTB_TEST_XTEST", "delivered");
        let _ = steps();

        // The whole sequence, in order: push, mark, find, focus, digit 3
        // (index 2), Return, pop.
        assert_eq!(run(&|| true, true, true), InjectOutcome::Delivered);
        assert_eq!(steps(), marked(&[FOCUS, DIGIT, ENTER]));
        // Revoked up front: not even a push.
        assert_eq!(run(&|| false, true, true), InjectOutcome::Unreachable);
        assert!(steps().is_empty());
        // Revoked DURING the focus wait (check #1 true, #2 false): no key.
        let calls = std::cell::Cell::new(0u32);
        let during = || {
            calls.set(calls.get() + 1);
            calls.get() == 1
        };
        assert_eq!(run(&during, true, true), InjectOutcome::Unreachable);
        assert_eq!(steps(), marked(&[FOCUS]));
        // Lost the claim (another tap, or the stamp failed): no key.
        assert_eq!(run(&|| true, false, true), InjectOutcome::Unreachable);
        assert_eq!(steps(), marked(&[FOCUS]));
        // Answered at the keyboard during the beat: the digit is out, the
        // Return is WITHHELD, and it is still Delivered (never retryable).
        assert_eq!(run(&|| true, true, false), InjectOutcome::Delivered);
        assert_eq!(steps(), marked(&[FOCUS, DIGIT]));
        assert_eq!(released.get(), 0, "nothing released while keys went out");

        // The digits step sent nothing: the claim is released, retryable.
        std::env::set_var("TINYCTB_TEST_XTEST", "digits");
        assert_eq!(run(&|| true, true, true), InjectOutcome::Unreachable);
        assert_eq!(steps(), marked(&[FOCUS]));
        assert_eq!(released.get(), 1);
        // A failed Return after the digit is still Delivered.
        std::env::set_var("TINYCTB_TEST_XTEST", "enter");
        assert_eq!(run(&|| true, true, true), InjectOutcome::Delivered);
        assert_eq!(steps(), marked(&[FOCUS, DIGIT]));
        // The digit step was KILLED at its deadline: a digit may be out, so
        // it is Delivered — never released for a retry, never followed by
        // Return.
        std::env::set_var("TINYCTB_TEST_XTEST", "digits-timeout");
        assert_eq!(run(&|| true, true, true), InjectOutcome::Delivered);
        assert_eq!(
            steps(),
            marked(&[FOCUS, "release 3"]),
            "a killed key step may have left the key down: released"
        );
        assert_eq!(released.get(), 1, "a timed-out digit keeps its claim");
        // The helper reports a key may be out but the sequence broke: the
        // same — Delivered, claim kept, no Return (its own finally released).
        std::env::set_var("TINYCTB_TEST_XTEST", "digits-partial");
        assert_eq!(run(&|| true, true, true), InjectOutcome::Delivered);
        assert_eq!(steps(), marked(&[FOCUS]));
        assert_eq!(released.get(), 1, "a partial digit keeps its claim");
        // A killed Return: still Delivered, keys released.
        std::env::set_var("TINYCTB_TEST_XTEST", "enter-timeout");
        assert_eq!(run(&|| true, true, true), InjectOutcome::Delivered);
        assert_eq!(steps(), marked(&[FOCUS, DIGIT, "release 3"]));
        // A wedged find / focus: nothing typed, title popped.
        std::env::set_var("TINYCTB_TEST_XTEST", "find-timeout");
        assert_eq!(run(&|| true, true, true), InjectOutcome::Unreachable);
        assert_eq!(steps(), ["push", "set", "pop"]);
        std::env::set_var("TINYCTB_TEST_XTEST", "focus-timeout");
        assert_eq!(run(&|| true, true, true), InjectOutcome::Unreachable);
        assert_eq!(steps(), marked(&[]));
        // No window shows the mark (another tab in front, tmux, a terminal
        // ignoring titles): nothing focused, nothing typed, title popped.
        std::env::set_var("TINYCTB_TEST_XTEST", "find");
        assert_eq!(run(&|| true, true, true), InjectOutcome::Unreachable);
        assert_eq!(steps(), ["push", "set", "pop"]);
        // The push went out but the mark did not (maybe cut mid-OSC): the
        // pop is already armed, and is preceded by CAN to abort the string.
        std::env::set_var("TINYCTB_TEST_XTEST", "set");
        assert_eq!(run(&|| true, true, true), InjectOutcome::Unreachable);
        assert_eq!(steps(), ["push", "cancel+pop"]);
        // The pts would not take the whole push (maybe cut mid-CSI): CAN
        // aborts the fragment, nothing to pop, nothing else happens at all.
        std::env::set_var("TINYCTB_TEST_XTEST", "push");
        assert_eq!(run(&|| true, true, true), InjectOutcome::Unreachable);
        assert_eq!(steps(), ["cancel"]);

        std::env::set_var("TINYCTB_TEST_XTEST", "delivered");
        // The pid now belongs to another incarnation (recycled), or the
        // process sits on another pts: the pts is never even written.
        for now in [
            "4242:778:/dev/pts/99",
            "4242:777:/dev/pts/98",
            "4243:777:/dev/pts/99",
        ] {
            std::env::set_var("TINYCTB_TEST_SESSION_TERMINAL_NOW", now);
            assert_eq!(
                run(&|| true, true, true),
                InjectOutcome::Unreachable,
                "{now}"
            );
            assert!(steps().is_empty(), "{now}");
        }
        std::env::remove_var("TINYCTB_TEST_SESSION_TERMINAL_NOW");
        // The session left its pts after the mark went up: no claim, no key.
        std::env::set_var("TINYCTB_TEST_SESSION_TERMINAL_LEAVES", "1");
        assert_eq!(run(&|| true, true, true), InjectOutcome::Unreachable);
        assert_eq!(steps(), marked(&[FOCUS]));
        std::env::remove_var("TINYCTB_TEST_SESSION_TERMINAL_LEAVES");
        assert_eq!(
            released.get(),
            1,
            "no claim was taken after the first release"
        );
        std::env::remove_var("TINYCTB_TEST_XTEST");
    }

    /// v0.2.19: the Return is withheld when the session leaves its pts during
    /// the beat between the digit and Return (the digit is out: Delivered).
    #[test]
    fn xtest_withholds_return_when_the_session_leaves_its_pts_after_the_digit() {
        let _guard = crate::state::test_env_lock();
        let terminal = crate::claude::SessionTerminal {
            pid: 4242,
            start: "777".to_string(),
            tty: std::path::PathBuf::from("/dev/pts/99"),
        };
        std::env::set_var("TINYCTB_TEST_XTEST", "delivered");
        let _ = XTEST_STEPS.with(|s| std::mem::take(&mut *s.borrow_mut()));
        // still_ours runs right before the Return; the session leaves then.
        let ours = || {
            std::env::set_var("TINYCTB_TEST_SESSION_TERMINAL_LEAVES", "1");
            true
        };
        let outcome = inject_option_via_xtest(
            "sess-xtest",
            &terminal,
            0,
            &XtestGates {
                still_open: &|| true,
                claim: &|| true,
                still_ours: &ours,
                release: &|| panic!("a digit was sent; nothing may be released"),
            },
        );
        std::env::remove_var("TINYCTB_TEST_SESSION_TERMINAL_LEAVES");
        std::env::remove_var("TINYCTB_TEST_XTEST");
        assert_eq!(outcome, InjectOutcome::Delivered);
        assert_eq!(
            XTEST_STEPS.with(|s| std::mem::take(&mut *s.borrow_mut())),
            [
                "push",
                "set",
                "find tinyctb-mark",
                "focus 44377815 tinyctb-mark",
                "digits 44377815 tinyctb-mark 1",
                "pop"
            ]
        );
    }

    /// v0.2.17: the capture helper's stub returns the remembered window id, and
    /// "none" reads as no capture.
    #[test]
    fn capture_reads_the_window_from_the_stub() {
        let _guard = crate::state::test_env_lock();
        std::env::set_var("TINYCTB_TEST_CAPTURE_WINDOW", "44304567");
        assert_eq!(capture_active_terminal_window(), Some(44304567));
        std::env::set_var("TINYCTB_TEST_CAPTURE_WINDOW", "none");
        assert_eq!(capture_active_terminal_window(), None);
        std::env::remove_var("TINYCTB_TEST_CAPTURE_WINDOW");
    }

    // ---- v0.2.33: a fork's SINGLE multi-select question ------------------

    /// REAL repaint bytes of a single multi-select dialog (Claude Code
    /// 2.1.346, 2026-12-13; from `Ask` to the end of the hint line): nothing
    /// ticked, the cursor on option 1.
    const SINGLE_REAL_CLEAR: &[u8] = b"Ask\x1b[22m\x1b[38;2;153;153;153m \xc2\xb7 \x1b[39mToppings\r\x1b[2C\x1b[2BSMQ:\x1b[8Gpick\x1b[13Gtoppings\r\x1b[2C\x1b[1B\x1b[38;2;177;185;249m\xe2\x9d\xaf\x1b[5G\x1b[38;2;153;153;153m1.\x1b[8G\x1b[39m[\x1b[10G]\x1b[12G\x1b[38;2;177;185;249mALPHA\r\x1b[11C\x1b[1B\x1b[38;2;153;153;153mAlpha topping\r\x1b[4C\x1b[1B2.\x1b[8G\x1b[39m[\x1b[10G]\x1b[12GBRAVO\r\x1b[11C\x1b[1B\x1b[38;2;153;153;153mBravo topping\r\x1b[4C\x1b[1B3.\x1b[8G\x1b[39m[\x1b[10G]\x1b[12GCHARLIE\r\x1b[11C\x1b[1B\x1b[38;2;153;153;153mCharlie topping\r\x1b[4C\x1b[1B4. \x1b[39m[\x1b[10G]\x1b[12G\x1b[38;2;153;153;153mType something else\r\x1b[7C\x1b[1B\x1b[39m\x1b[1mSubmit\r\x1b[2C\x1b[2B\x1b[22m\x1b[38;2;153;153;153m\xe2\x86\x91/\xe2\x86\x93 to navigate \xc2\xb7 space to toggle \xc2\xb7 esc to cancel";
    /// The same dialog after `1` and `3`: options 1 and 3 ticked.
    const SINGLE_REAL_TICKED: &[u8] = b"Ask\x1b[22m\x1b[38;2;153;153;153m \xc2\xb7 \x1b[39mToppings\r\x1b[2C\x1b[2BSMQ:\x1b[8Gpick\x1b[13Gtoppings\r\x1b[2C\x1b[1B\x1b[38;2;177;185;249m\xe2\x9d\xaf\x1b[5G\x1b[38;2;153;153;153m1.\x1b[8G\x1b[38;2;78;186;101m[\xe2\x9c\x94]\x1b[12G\x1b[38;2;177;185;249mALPHA\r\x1b[11C\x1b[1B\x1b[38;2;153;153;153mAlpha topping\r\x1b[4C\x1b[1B2.\x1b[8G\x1b[39m[\x1b[10G]\x1b[12GBRAVO\r\x1b[11C\x1b[1B\x1b[38;2;153;153;153mBravo topping\r\x1b[4C\x1b[1B3.\x1b[8G\x1b[38;2;78;186;101m[\xe2\x9c\x94]\x1b[12G\x1b[39mCHARLIE\r\x1b[11C\x1b[1B\x1b[38;2;153;153;153mCharlie topping\r\x1b[4C\x1b[1B4. \x1b[39m[\x1b[10G]\x1b[12G\x1b[38;2;153;153;153mType something else\r\x1b[7C\x1b[1B\x1b[39m\x1b[1mSubmit\r\x1b[2C\x1b[2B\x1b[22m\x1b[38;2;153;153;153m\xe2\x86\x91/\xe2\x86\x93 to navigate \xc2\xb7 space to toggle \xc2\xb7 esc to cancel";
    /// Then `→`: the cursor on `Submit`.
    const SINGLE_REAL_ON_SUBMIT: &[u8] = b"Ask\x1b[22m\x1b[38;2;153;153;153m \xc2\xb7 \x1b[39mToppings\r\x1b[2C\x1b[2BSMQ:\x1b[8Gpick\x1b[13Gtoppings\r\x1b[4C\x1b[1B\x1b[38;2;153;153;153m1.\x1b[8G\x1b[38;2;78;186;101m[\xe2\x9c\x94]\x1b[12G\x1b[39mALPHA\r\x1b[11C\x1b[1B\x1b[38;2;153;153;153mAlpha topping\r\x1b[4C\x1b[1B2.\x1b[8G\x1b[39m[\x1b[10G]\x1b[12GBRAVO\r\x1b[11C\x1b[1B\x1b[38;2;153;153;153mBravo topping\r\x1b[4C\x1b[1B3.\x1b[8G\x1b[38;2;78;186;101m[\xe2\x9c\x94]\x1b[12G\x1b[39mCHARLIE\r\x1b[11C\x1b[1B\x1b[38;2;153;153;153mCharlie topping\r\x1b[4C\x1b[1B4. \x1b[39m[\x1b[10G]\x1b[12G\x1b[38;2;153;153;153mType something else\r\x1b[2C\x1b[1B\x1b[38;2;177;185;249m\xe2\x9d\xaf\x1b[8G\x1b[1mSubmit\r\x1b[2C\x1b[2B\x1b[22m\x1b[38;2;153;153;153m\xe2\x86\x91/\xe2\x86\x93 to navigate \xc2\xb7 enter to confirm \xc2\xb7 esc to cancel";
    /// A fresh dialog with the cursor moved down onto the free-text row: its
    /// hint ALSO says `enter to confirm`, and a digit there is typed as text.
    const SINGLE_REAL_FREE_TEXT_ROW: &[u8] = b"Ask\x1b[22m\x1b[38;2;153;153;153m \xc2\xb7 \x1b[39mToppings\r\x1b[2C\x1b[2BSMQ:\x1b[8Gpick\x1b[13Gtoppings\r\x1b[4C\x1b[1B\x1b[38;2;153;153;153m1.\x1b[8G\x1b[39m[\x1b[10G]\x1b[12GALPHA\r\x1b[11C\x1b[1B\x1b[38;2;153;153;153mAlpha topping\r\x1b[4C\x1b[1B2.\x1b[8G\x1b[39m[\x1b[10G]\x1b[12GBRAVO\r\x1b[11C\x1b[1B\x1b[38;2;153;153;153mBravo topping\r\x1b[4C\x1b[1B3.\x1b[8G\x1b[39m[\x1b[10G]\x1b[12GCHARLIE\r\x1b[11C\x1b[1B\x1b[38;2;153;153;153mCharlie topping\r\x1b[2C\x1b[1B\x1b[38;2;177;185;249m\xe2\x9d\xaf\x1b[5G\x1b[38;2;153;153;153m4. \x1b[39m[\x1b[10G]\x1b[12G\x1b[2mType something else\r\x1b[7C\x1b[1B\x1b[22m\x1b[1mSubmit\r\x1b[2C\x1b[2B\x1b[22m\x1b[38;2;153;153;153m\xe2\x86\x91/\xe2\x86\x93 to navigate \xc2\xb7 enter to confirm \xc2\xb7 ctrl+g to edit in VS Code \xc2\xb7 esc to cancel";

    fn set_of(indexes: &[usize]) -> std::collections::BTreeSet<usize> {
        indexes.iter().copied().collect()
    }

    /// One full repaint, as the TUI writes it: the erase, the screen, the
    /// cursor parked.
    fn render(body: &[u8]) -> Vec<u8> {
        [
            b"\x1b[2J\x1b[H".as_slice(),
            body,
            b"\x1b[39m\x1b[50;1H\x1b[41;3H",
        ]
        .concat()
    }

    /// The single-dialog reader on REAL repaint bytes: which row the cursor
    /// is on and which boxes are ticked — and that the free-text row, whose
    /// hint also reads `enter to confirm`, is never taken for `Submit`.
    #[test]
    fn single_render_state_reads_real_repaints() {
        assert_eq!(
            single_render_state(SINGLE_REAL_CLEAR, 3),
            Some(SingleScreen {
                on_options: true,
                on_submit: false,
                boxes: Some(set_of(&[])),
            })
        );
        assert_eq!(
            single_render_state(SINGLE_REAL_TICKED, 3),
            Some(SingleScreen {
                on_options: true,
                on_submit: false,
                boxes: Some(set_of(&[0, 2])),
            })
        );
        assert_eq!(
            single_render_state(SINGLE_REAL_ON_SUBMIT, 3),
            Some(SingleScreen {
                on_options: false,
                on_submit: true,
                boxes: Some(set_of(&[0, 2])),
            })
        );
        assert_eq!(
            single_render_state(SINGLE_REAL_FREE_TEXT_ROW, 3),
            Some(SingleScreen {
                on_options: false,
                on_submit: false,
                boxes: Some(set_of(&[])),
            })
        );
        // Claude Code 2.1.340 capitalised the hint (`Space to toggle`).
        let older = String::from_utf8_lossy(SINGLE_REAL_CLEAR)
            .replace("space to toggle", "Space to toggle")
            .replace("esc to cancel", "Esc to cancel");
        assert!(single_render_state(older.as_bytes(), 3).is_some_and(|s| s.on_options));
        // Sol v0.2.33 r1: a render that MISSED an option row is unreadable —
        // not "that row is clear". Here row 3's box never made it in, and a
        // question with four options is missing its fourth row.
        let cut = String::from_utf8_lossy(SINGLE_REAL_TICKED)
            .replace("3.\x1b[8G\x1b[38;2;78;186;101m[\u{2714}]", "3.\x1b[8G");
        assert!(single_render_state(cut.as_bytes(), 3)
            .is_some_and(|s| s.on_options && s.boxes.is_none()));
        assert!(single_render_state(SINGLE_REAL_TICKED, 4).is_some_and(|s| s.boxes.is_none()));
        // A row drawn twice is not one render of this dialog.
        let twice = [SINGLE_REAL_TICKED, SINGLE_REAL_TICKED].concat();
        assert!(single_render_state(&twice, 3).is_some_and(|s| s.boxes.is_none()));
        // Sol v0.2.33 r3: an option's own text may QUOTE the hint. Within a
        // render the dialog's bottom line is the last hint, whatever the
        // text above it says — neither wording moves the reading.
        for quoted in ["press space to toggle it", "then enter to confirm"] {
            let spoof =
                String::from_utf8_lossy(SINGLE_REAL_TICKED).replace("Charlie topping", quoted);
            assert_eq!(
                single_render_state(spoof.as_bytes(), 3),
                Some(SingleScreen {
                    on_options: true,
                    on_submit: false,
                    boxes: Some(set_of(&[0, 2])),
                }),
                "{quoted}"
            );
            let spoof =
                String::from_utf8_lossy(SINGLE_REAL_ON_SUBMIT).replace("Charlie topping", quoted);
            assert_eq!(
                single_render_state(spoof.as_bytes(), 3),
                Some(SingleScreen {
                    on_options: false,
                    on_submit: true,
                    boxes: Some(set_of(&[0, 2])),
                }),
                "{quoted}"
            );
        }
        // A MULTI-question dialog's multi-select tab (2.1.346) shows the
        // same toggle hint after `←/→ to switch`: not this dialog. The same
        // words in an option's text above the hint line change nothing.
        let tabbed = String::from_utf8_lossy(SINGLE_REAL_CLEAR).replace(
            "to navigate \u{b7} space to toggle",
            "to navigate \u{b7} \u{2190}/\u{2192} to switch \u{b7} space to toggle",
        );
        assert_eq!(single_render_state(tabbed.as_bytes(), 3), None);
        let quoted = String::from_utf8_lossy(SINGLE_REAL_CLEAR)
            .replace("Charlie topping", "use \u{2190}/\u{2192} to switch tabs");
        assert!(single_render_state(quoted.as_bytes(), 3).is_some_and(|s| s.on_options));
        // No dialog in the render.
        assert_eq!(single_render_state(b"\xe2\x9d\xaf working...", 3), None);
    }

    /// A CAPTURE is read through exactly one render — the last complete one
    /// that shows the dialog — never a mix of two (Sol v0.2.33 r1–r3).
    #[test]
    fn single_screen_state_reads_only_the_last_complete_render() {
        let ticked = Some(set_of(&[0, 2]));
        // Bytes outside any complete render are not a reading at all.
        assert_eq!(single_screen_state(SINGLE_REAL_TICKED, 3), None);
        assert_eq!(
            single_screen_state(&render(b"\xe2\x9d\xaf working..."), 3),
            None
        );
        // A multi-question dialog's tab has another hint: not this dialog.
        assert_eq!(
            single_screen_state(&render(checkbox_frame("\u{2610} Size", &[]).as_bytes()), 3),
            None
        );
        // Two repaints in one capture: the LAST one is the screen.
        let two = [render(SINGLE_REAL_ON_SUBMIT), render(SINGLE_REAL_TICKED)].concat();
        assert!(single_screen_state(&two, 3)
            .is_some_and(|s| s.on_options && !s.on_submit && s.boxes == ticked));
        let two = [render(SINGLE_REAL_TICKED), render(SINGLE_REAL_ON_SUBMIT)].concat();
        assert!(single_screen_state(&two, 3)
            .is_some_and(|s| s.on_submit && !s.on_options && s.boxes == ticked));
        // Sol v0.2.33 r2: an older complete repaint (only option 1 ticked)
        // and then the current one, whose row 3 did not make it in — the old
        // row 3 must not complete the new render.
        let old_frame = String::from_utf8_lossy(SINGLE_REAL_TICKED).replace(
            "3.\x1b[8G\x1b[38;2;78;186;101m[\u{2714}]",
            "3.\x1b[8G\x1b[39m[\x1b[10G]",
        );
        let old = render(old_frame.as_bytes());
        assert!(single_screen_state(&old, 3).is_some_and(|s| s.boxes == Some(set_of(&[0]))));
        let cut = String::from_utf8_lossy(SINGLE_REAL_TICKED)
            .replace("3.\x1b[8G\x1b[38;2;78;186;101m[\u{2714}]", "3.\x1b[8G");
        let stale = [old.clone(), render(cut.as_bytes())].concat();
        assert!(single_screen_state(&stale, 3).is_some_and(|s| s.on_options && s.boxes.is_none()));
        // … and the same old repaint followed by the complete current one
        // reads the current one.
        let fresh = [old.clone(), render(SINGLE_REAL_TICKED)].concat();
        assert!(single_screen_state(&fresh, 3).is_some_and(|s| s.boxes == ticked));
        // A newer render that has BEGUN (no closing marker yet) and already
        // redraws the dialog: what the last complete render shows is old.
        let begun = [old.as_slice(), ERASE_DISPLAY, SINGLE_REAL_TICKED].concat();
        assert_eq!(single_screen_state(&begun, 3), None);
        // A later small update that redraws a box (a key at the PC, or our
        // own key's echo arriving late) makes the reading stale too …
        let diff = "\x1b[H\r\x1b[7C\x1b[44B\x1b[38;2;78;186;101m[\u{2714}]"
            .as_bytes()
            .to_vec();
        let changed = [render(SINGLE_REAL_TICKED), diff.clone()].concat();
        assert!(single_screen_state(&changed, 3).is_some_and(|s| s.boxes.is_none()));
        // … while the same diff BEFORE the repaint is simply superseded, and
        // a later render that touches nothing of the dialog (a status line's
        // clock) changes nothing.
        let settled = [diff, render(SINGLE_REAL_TICKED)].concat();
        assert!(single_screen_state(&settled, 3).is_some_and(|s| s.boxes == ticked));
        let clock = [
            render(SINGLE_REAL_TICKED),
            b"\x1b[50;1H\x1b[2K 12s \xc2\xb7 esc".to_vec(),
        ]
        .concat();
        assert!(single_screen_state(&clock, 3).is_some_and(|s| s.on_options && s.boxes == ticked));
        // Sol v0.2.33 r3: hint words quoted in an option's text do not move
        // any border — a capture of two such repaints still reads the last.
        let spoof = String::from_utf8_lossy(SINGLE_REAL_TICKED)
            .replace("Charlie topping", "press space to toggle it");
        let spoofed = [render(spoof.as_bytes()), render(spoof.as_bytes())].concat();
        assert!(single_screen_state(&spoofed, 3).is_some_and(|s| s.on_options && s.boxes == ticked));
    }

    #[derive(Clone, Copy, PartialEq)]
    pub(crate) enum SingleCursor {
        Option1,
        FreeText,
        Submit,
    }

    /// A single multi-select dialog's repaint, built the way the real one is
    /// drawn (see the `SINGLE_REAL_*` fixtures): three options, the
    /// free-text row, `Submit`, the hint — one render, between the
    /// synchronized-update markers.
    pub(crate) fn single_frame(ticked: &[usize], cursor: SingleCursor) -> String {
        const CURSOR: &str = "\x1b[2C\x1b[1B\x1b[38;2;177;185;249m\u{276f}";
        let mut frame =
            String::from("\x1b[2J\x1b[H\u{2500}\u{2500}\r\x1b[2C\x1b[1B\x1b[1mAsk\x1b[22m \u{b7} Size\r\x1b[2C\x1b[2BPick sizes\r");
        for i in 0..3 {
            let lead = if cursor == SingleCursor::Option1 && i == 0 {
                format!("{CURSOR}\x1b[5G")
            } else {
                "\x1b[4C\x1b[1B".to_string()
            };
            let mark = if ticked.contains(&i) {
                "\x1b[38;2;78;186;101m[\u{2714}]".to_string()
            } else {
                "\x1b[39m[\x1b[10G]".to_string()
            };
            frame.push_str(&format!(
                "{lead}\x1b[38;2;153;153;153m{}.\x1b[8G{mark}\x1b[12GOpt{i}\r",
                i + 1
            ));
        }
        let lead = if cursor == SingleCursor::FreeText {
            format!("{CURSOR}\x1b[5G")
        } else {
            "\x1b[4C\x1b[1B".to_string()
        };
        frame.push_str(&format!(
            "{lead}4. \x1b[39m[\x1b[10G]\x1b[12GType something else\r"
        ));
        if cursor == SingleCursor::Submit {
            frame.push_str(&format!("{CURSOR}\x1b[8G\x1b[1mSubmit\r"));
        } else {
            frame.push_str("\x1b[7C\x1b[1B\x1b[39m\x1b[1mSubmit\r");
        }
        let hint = match cursor {
            SingleCursor::Option1 => "space to toggle",
            SingleCursor::FreeText => "enter to confirm \u{b7} ctrl+g to edit in VS Code",
            SingleCursor::Submit => "enter to confirm",
        };
        frame.push_str(&format!(
            "\x1b[2C\x1b[2B\x1b[22m\u{2191}/\u{2193} to navigate \u{b7} {hint} \u{b7} esc to cancel\x1b[39m\x1b[50;1H\x1b[41;3H\n"
        ));
        frame
    }

    fn single_test_inject(indexes: &[usize], ok: impl Fn() -> bool) -> InjectOutcome {
        inject_single_checked_timed(
            "sess-x",
            indexes,
            3,
            Duration::from_millis(400),
            Duration::from_millis(120),
            Duration::from_millis(120),
            ok,
        )
        .expect("inject")
    }

    /// The whole pass: a clear dialog gets one digit per ticked box — each
    /// read back off the screen — then `→`, and only once the cursor is seen
    /// on `Submit` with exactly those boxes, Enter.
    #[test]
    fn a_single_multi_select_dialog_is_ticked_verified_and_submitted() {
        let _guard = crate::state::test_env_lock();
        let dir = std::env::temp_dir().join(format!("tinyctb-single-ok-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let capture = dir.join("keys.bin");
        let stub = staged_attach_stub(
            &dir,
            &[
                (single_frame(&[], SingleCursor::Option1), 1),  // "1"
                (single_frame(&[0], SingleCursor::Option1), 1), // "3"
                (single_frame(&[0, 2], SingleCursor::Option1), 3), // →
                (single_frame(&[0, 2], SingleCursor::Submit), 1), // Enter
                ("\u{25cf} Answered Claude's questions".to_string(), 0),
            ],
            &capture,
        );
        std::env::set_var("TINYCTB_TEST_ATTACH", &stub);
        let _ = take_enter_sent();
        let outcome = single_test_inject(&[0, 2], || true);
        std::env::remove_var("TINYCTB_TEST_ATTACH");
        assert_eq!(outcome, InjectOutcome::Delivered);
        assert!(take_enter_sent(), "the pass pressed the dialog's Enter");
        assert_eq!(read_keys(&capture, 6), b"13\x1b[C\r".to_vec());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Nothing is typed into a dialog that is not a clear one with the
    /// cursor on an option row: a box already ticked at the keyboard (a
    /// toggle would flip it off), the cursor on the free-text row (a digit
    /// would be typed as text), a multi-question dialog (not this question).
    #[test]
    fn a_single_dialog_that_is_not_clear_and_on_an_option_gets_no_key() {
        let _guard = crate::state::test_env_lock();
        for (name, frame) in [
            ("ticked", single_frame(&[1], SingleCursor::Option1)),
            ("freetext", single_frame(&[], SingleCursor::FreeText)),
            ("submit", single_frame(&[], SingleCursor::Submit)),
            ("tabbed", checkbox_frame("\u{2610} Size", &[])),
        ] {
            let dir = std::env::temp_dir()
                .join(format!("tinyctb-single-no-{name}-{}", std::process::id()));
            std::fs::create_dir_all(&dir).expect("dir");
            let capture = dir.join("keys.bin");
            let stub = live_attach_stub(&dir, &frame, &frame, &capture, 1);
            std::env::set_var("TINYCTB_TEST_ATTACH", &stub);
            let outcome = single_test_inject(&[0, 2], || true);
            std::env::remove_var("TINYCTB_TEST_ATTACH");
            assert_eq!(outcome, InjectOutcome::Unreachable, "{name}");
            assert!(read_keys(&capture, 1).is_empty(), "{name}: nothing typed");
            std::fs::remove_dir_all(&dir).ok();
        }
    }

    /// Sol v0.2.33 r1: a dialog whose option rows cannot ALL be read (here a
    /// four-option question of which only three rows ever show) is not
    /// verifiably clear — nothing is typed, and the vote stays retryable.
    #[test]
    fn a_single_dialog_whose_rows_cannot_all_be_read_gets_no_key() {
        let _guard = crate::state::test_env_lock();
        let dir = std::env::temp_dir().join(format!("tinyctb-single-rows-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let capture = dir.join("keys.bin");
        let frame = single_frame(&[], SingleCursor::Option1);
        let stub = live_attach_stub(&dir, &frame, &frame, &capture, 1);
        std::env::set_var("TINYCTB_TEST_ATTACH", &stub);
        let outcome = inject_single_checked_timed(
            "sess-x",
            &[0, 3],
            4,
            Duration::from_millis(400),
            Duration::from_millis(60),
            Duration::from_millis(60),
            || true,
        )
        .expect("inject");
        std::env::remove_var("TINYCTB_TEST_ATTACH");
        assert_eq!(outcome, InjectOutcome::Unreachable);
        assert!(read_keys(&capture, 1).is_empty(), "nothing typed");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// The screen after a toggle is not the set typed so far (here: the
    /// keyboard ticked another box meanwhile) — stop before the next toggle
    /// and before any Submit: `PartlyTyped`.
    #[test]
    fn a_single_dialog_that_disagrees_after_a_toggle_stops() {
        let _guard = crate::state::test_env_lock();
        let dir = std::env::temp_dir().join(format!("tinyctb-single-dis-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let capture = dir.join("keys.bin");
        let stub = staged_attach_stub(
            &dir,
            &[
                (single_frame(&[], SingleCursor::Option1), 1),
                (single_frame(&[0, 1], SingleCursor::Option1), 1),
            ],
            &capture,
        );
        std::env::set_var("TINYCTB_TEST_ATTACH", &stub);
        let _ = take_enter_sent();
        let outcome = single_test_inject(&[0, 2], || true);
        std::env::remove_var("TINYCTB_TEST_ATTACH");
        assert_eq!(outcome, InjectOutcome::PartlyTyped);
        assert!(!take_enter_sent());
        assert_eq!(
            read_keys(&capture, 2),
            b"1".to_vec(),
            "only the first toggle"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Revoked between the toggles (the PC keyboard moved, or the question
    /// was settled): the first toggle is in, nothing more is typed.
    #[test]
    fn a_single_dialog_stops_between_toggles_when_revoked() {
        let _guard = crate::state::test_env_lock();
        let dir = std::env::temp_dir().join(format!("tinyctb-single-rev-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let capture = dir.join("keys.bin");
        let stub = staged_attach_stub(
            &dir,
            &[
                (single_frame(&[], SingleCursor::Option1), 1),
                (single_frame(&[0], SingleCursor::Option1), 1),
            ],
            &capture,
        );
        std::env::set_var("TINYCTB_TEST_ATTACH", &stub);
        let calls = std::cell::Cell::new(0u32);
        let outcome = single_test_inject(&[0, 2], || {
            calls.set(calls.get() + 1);
            // #1 dialog up, #2 right before the first toggle; #3, between the
            // toggles, fails.
            calls.get() <= 2
        });
        std::env::remove_var("TINYCTB_TEST_ATTACH");
        assert_eq!(outcome, InjectOutcome::PartlyTyped);
        assert_eq!(read_keys(&capture, 2), b"1".to_vec());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Every toggle went in, but after `→` the cursor is not seen on
    /// `Submit`: Enter is withheld — `SubmitPending`, the ticks stay in.
    #[test]
    fn a_single_dialog_whose_cursor_is_not_on_submit_gets_no_enter() {
        let _guard = crate::state::test_env_lock();
        let dir = std::env::temp_dir().join(format!("tinyctb-single-pend-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let capture = dir.join("keys.bin");
        let stub = staged_attach_stub(
            &dir,
            &[
                (single_frame(&[], SingleCursor::Option1), 1),
                (single_frame(&[0], SingleCursor::Option1), 3),
                // The walk did not land: still on the option rows.
                (single_frame(&[0], SingleCursor::Option1), 1),
            ],
            &capture,
        );
        std::env::set_var("TINYCTB_TEST_ATTACH", &stub);
        let _ = take_enter_sent();
        let outcome = single_test_inject(&[0], || true);
        std::env::remove_var("TINYCTB_TEST_ATTACH");
        assert_eq!(outcome, InjectOutcome::SubmitPending);
        assert!(!take_enter_sent());
        // A fifth byte — Enter — would complete the last stage's capture.
        assert_eq!(read_keys(&capture, 5), b"1\x1b[C".to_vec());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Submit-only recovery: the dialog still shows exactly the boxes the
    /// phone ticked, so the cursor is walked onto `Submit` and Enter pressed
    /// — no digit is typed again.
    #[test]
    fn single_submit_only_submits_our_ticked_dialog_without_retyping() {
        let _guard = crate::state::test_env_lock();
        let _wait = crate::state::EnvVarGuard::set("TINYCTB_TEST_ATTACH_WAIT_MS", "400");
        let dir = std::env::temp_dir().join(format!("tinyctb-single-sub-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let capture = dir.join("keys.bin");
        let stub = staged_attach_stub(
            &dir,
            &[
                (single_frame(&[0, 2], SingleCursor::Option1), 3),
                (single_frame(&[0, 2], SingleCursor::Submit), 1),
                ("\u{25cf} Answered Claude's questions".to_string(), 0),
            ],
            &capture,
        );
        std::env::set_var("TINYCTB_TEST_ATTACH", &stub);
        let outcome = inject_single_submit_only("sess-x", &[2, 0], 3, || true).expect("submit");
        std::env::remove_var("TINYCTB_TEST_ATTACH");
        assert_eq!(outcome, InjectOutcome::Delivered);
        assert_eq!(read_keys(&capture, 4), b"\x1b[C\r".to_vec());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// The recovery presses nothing on a dialog that does not show exactly
    /// the phone's boxes (changed at the keyboard, or another question), or
    /// whose cursor sits on the free-text row.
    #[test]
    fn single_submit_only_is_withheld_for_a_dialog_that_is_not_ours() {
        let _guard = crate::state::test_env_lock();
        let _wait = crate::state::EnvVarGuard::set("TINYCTB_TEST_ATTACH_WAIT_MS", "400");
        for (name, frame) in [
            ("other", single_frame(&[0, 1], SingleCursor::Option1)),
            ("clear", single_frame(&[], SingleCursor::Submit)),
            ("freetext", single_frame(&[0, 2], SingleCursor::FreeText)),
        ] {
            let dir = std::env::temp_dir().join(format!(
                "tinyctb-single-subno-{name}-{}",
                std::process::id()
            ));
            std::fs::create_dir_all(&dir).expect("dir");
            let capture = dir.join("keys.bin");
            let stub = live_attach_stub(&dir, &frame, &frame, &capture, 1);
            std::env::set_var("TINYCTB_TEST_ATTACH", &stub);
            let outcome = inject_single_submit_only("sess-x", &[0, 2], 3, || true).expect("submit");
            std::env::remove_var("TINYCTB_TEST_ATTACH");
            assert_eq!(outcome, InjectOutcome::Unreachable, "{name}");
            assert!(read_keys(&capture, 1).is_empty(), "{name}: nothing typed");
            std::fs::remove_dir_all(&dir).ok();
        }
    }

    // ---- v0.2.33: the tab bar of Claude Code 2.1.346 ----------------------

    fn bar(answered: usize, unanswered: usize, current: &str, index: usize) -> Option<TabBar> {
        Some(TabBar {
            answered,
            unanswered,
            current: Some(current.to_string()),
            current_index: Some(index),
        })
    }

    /// The 2.1.346 bar on REAL bytes (2026-12-13; three questions — a CJK
    /// two-word header, `Toppings`, `Size` — walked with the arrow keys):
    /// which tab is current (reverse video), which are answered (` ✔`), and
    /// where `Submit` sits. Unstyled spaces arrive as cursor jumps, so tabs
    /// are told apart by columns.
    #[test]
    fn ask_bar_state_reads_real_2_1_346_bars() {
        let fresh = "\x1b[1mAsk\x1b[7G\x1b[7m \u{914d}\u{8272} \u{65b9}\u{6848} \x1b[20G\x1b[27m\x1b[22mToppings\x1b[31GSize\x1b[38GSubmit\r";
        assert_eq!(
            ask_bar_state(fresh.as_bytes()),
            bar(0, 3, "\u{2610} \u{914d}\u{8272} \u{65b9}\u{6848}", 0)
        );
        // Tab 1 answered at the keyboard; tab 2 (multi-select) current, clear.
        let second = "\x1b[1mAsk\x1b[8G\x1b[22m\u{914d}\u{8272}\x1b[13G\u{65b9}\u{6848}\x1b[18G\u{2714}\x1b[21G\x1b[1m\x1b[7m Toppings \x1b[33G\x1b[27m\x1b[22mSize\x1b[40GSubmit\r";
        assert_eq!(
            ask_bar_state(second.as_bytes()),
            bar(1, 2, "\u{2610} Toppings", 1)
        );
        // … and after a box was ticked on it: the current tab reads answered.
        let ticked = "\x1b[1mAsk\x1b[8G\x1b[22m\u{914d}\u{8272}\x1b[13G\u{65b9}\u{6848}\x1b[18G\u{2714}\x1b[21G\x1b[1m\x1b[7m Toppings \u{2714} \x1b[35G\x1b[27m\x1b[22mSize\x1b[42GSubmit\r";
        assert_eq!(
            ask_bar_state(ticked.as_bytes()),
            bar(2, 1, "\u{2612} Toppings", 1)
        );
        let third = "\x1b[1mAsk\x1b[8G\x1b[22m\u{914d}\u{8272}\x1b[13G\u{65b9}\u{6848}\x1b[18G\u{2714}\x1b[22GToppings\x1b[31G\u{2714}\x1b[34G\x1b[1m\x1b[7m Size \x1b[42G\x1b[27m\x1b[22mSubmit\r";
        assert_eq!(
            ask_bar_state(third.as_bytes()),
            bar(2, 1, "\u{2610} Size", 2)
        );
        // Back on the first tab, answered.
        let first_done = "\x1b[1mAsk\x1b[7G\x1b[7m \u{914d}\u{8272} \u{65b9}\u{6848} \u{2714} \x1b[22G\x1b[27m\x1b[22mToppings\x1b[31G\u{2714}\x1b[35GSize\x1b[42GSubmit\r";
        assert_eq!(
            ask_bar_state(first_done.as_bytes()),
            bar(2, 1, "\u{2612} \u{914d}\u{8272} \u{65b9}\u{6848}", 0)
        );
        // On Submit with one tab unanswered, then with all three answered.
        let partial = "\x1b[1mAsk\x1b[8G\x1b[22m\u{914d}\u{8272}\x1b[13G\u{65b9}\u{6848}\x1b[18G\u{2714}\x1b[22GToppings\x1b[31G\u{2714}\x1b[35GSize\x1b[41G\x1b[1m\x1b[7m Submit \r";
        assert_eq!(
            ask_bar_state(partial.as_bytes()),
            bar(2, 1, "\u{2714} Submit", 3)
        );
        let done = "\x1b[1mAsk\x1b[8G\x1b[22m\u{914d}\u{8272}\x1b[13G\u{65b9}\u{6848}\x1b[18G\u{2714}\x1b[22GToppings\x1b[31G\u{2714}\x1b[35GSize\x1b[40G\u{2714}\x1b[43G\x1b[1m\x1b[7m Submit \r";
        assert_eq!(
            ask_bar_state(done.as_bytes()),
            bar(3, 0, "\u{2714} Submit", 3)
        );
        // The bar is read through `tab_bar_state` off the last complete
        // repaint — the dialog opening the way it really does: a rule, then
        // the bar on the next line, two columns in.
        let opened =
            |bar: &str| render(format!("\u{2500}\u{2500}\r\x1b[2C\x1b[1B{bar}").as_bytes());
        let capture = [opened(fresh), opened(third), b"\x1b[50;1H 12s".to_vec()].concat();
        assert_eq!(tab_bar_state(&capture), bar(2, 1, "\u{2610} Size", 2));
        // A SINGLE question's header line (`Ask · Toppings`) is no bar, nor
        // is a line cut before its end.
        assert_eq!(ask_bar_state(SINGLE_REAL_CLEAR), None);
        assert_eq!(
            ask_bar_state(b"\x1b[1mAsk\x1b[22m \xc2\xb7 Toppings\r"),
            None
        );
        assert_eq!(ask_bar_state(&fresh.as_bytes()[..fresh.len() - 1]), None);
        // No tab current, or two: not a bar we can use.
        let none_current = fresh.replace("\x1b[7m", "");
        assert_eq!(ask_bar_state(none_current.as_bytes()), None);
    }

    /// A 2.1.346 dialog of two questions (`Color`, `Size`) for the stubs:
    /// one render — the bar with `current` in reverse video (2 = Submit) and
    /// ` ✔` after each answered tab, then `body`.
    fn ask_frame(answered: [bool; 2], current: usize, body: &str) -> String {
        let mut frame = String::from("\x1b[2J\x1b[H\u{2500}\u{2500}\r\x1b[2C\x1b[1B\x1b[1mAsk");
        let mut col = 6;
        let names = ["Color", "Size", "Submit"];
        for (i, name) in names.iter().enumerate() {
            let done = i < 2 && answered[i];
            if i == current {
                // Padded and reversed, one blank column before it.
                col += 1;
                let text = if done {
                    format!(" {name} \u{2714} ")
                } else {
                    format!(" {name} ")
                };
                frame.push_str(&format!("\x1b[{col}G\x1b[1m\x1b[7m{text}\x1b[27m\x1b[22m"));
                col += text.chars().count();
            } else {
                // Two blank columns before the name.
                col += 2;
                frame.push_str(&format!("\x1b[{col}G{name}"));
                col += name.len();
                if done {
                    frame.push_str(&format!("\x1b[{}G\u{2714}", col + 1));
                    col += 2;
                }
            }
        }
        frame.push_str("\r\x1b[2C\x1b[2B");
        frame.push_str(body);
        frame.push_str("\x1b[39m\x1b[50;1H\x1b[41;3H\n");
        frame
    }

    const ASK_SELECT_BODY: &str = "Pick one\r\x1b[2C\x1b[1B\u{276f}\x1b[5G1.\x1b[8GRed\r\x1b[4C\x1b[1B2.\x1b[8GGreen\r\x1b[2C\x1b[2B\u{2191}/\u{2193} to navigate \u{b7} \u{2190}/\u{2192} to switch \u{b7} enter to select \u{b7} esc to cancel";
    const ASK_SUBMIT_BODY: &str = "\u{276f}\x1b[5G1. Submit answers\r\x1b[4C\x1b[1B2. Cancel\r\x1b[2C\x1b[2B\u{2191}/\u{2193} to navigate \u{b7} \u{2190}/\u{2192} to switch \u{b7} enter to select \u{b7} esc to cancel";

    /// A multi-select tab's body on the 2.1.346 dialog: three option rows,
    /// the free-text row, `Next`, and the toggle hint.
    fn ask_boxes_body(ticked: &[usize]) -> String {
        let mut body = String::from("Pick some\r");
        for i in 0..3 {
            let mark = if ticked.contains(&i) {
                "\x1b[38;2;78;186;101m[\u{2714}]".to_string()
            } else {
                "\x1b[39m[\x1b[10G]".to_string()
            };
            body.push_str(&format!(
                "\x1b[4C\x1b[1B{}.\x1b[8G{mark}\x1b[12GOpt{i}\r",
                i + 1
            ));
        }
        body.push_str("\x1b[4C\x1b[1B4. \x1b[39m[\x1b[10G]\x1b[12GType something else\r\x1b[7C\x1b[1BNext\r\x1b[2C\x1b[2B\u{2191}/\u{2193} to navigate \u{b7} \u{2190}/\u{2192} to switch \u{b7} space to toggle \u{b7} esc to cancel");
        body
    }

    /// The stub frames parse as the real bar does.
    #[test]
    fn ask_frame_stubs_read_like_the_real_bar() {
        let f = ask_frame([false, false], 0, ASK_SELECT_BODY);
        assert_eq!(tab_bar_state(f.as_bytes()), bar(0, 2, "\u{2610} Color", 0));
        let f = ask_frame([true, false], 1, &ask_boxes_body(&[]));
        assert_eq!(
            tab_screen_state(f.as_bytes(), Some(3)),
            (bar(1, 1, "\u{2610} Size", 1), Some(set_of(&[])))
        );
        let f = ask_frame([true, true], 1, &ask_boxes_body(&[0, 2]));
        assert_eq!(
            tab_screen_state(f.as_bytes(), Some(3)),
            (bar(2, 0, "\u{2612} Size", 1), Some(set_of(&[0, 2])))
        );
        // A question of four options: the fourth row is not on this render.
        assert_eq!(tab_screen_state(f.as_bytes(), Some(4)).1, None);
        let f = ask_frame([true, true], 2, ASK_SUBMIT_BODY);
        assert_eq!(tab_bar_state(f.as_bytes()), bar(2, 0, "\u{2714} Submit", 2));
        // A render that has begun after it and redraws a box: unreadable.
        let mut stale = ask_frame([true, false], 1, &ask_boxes_body(&[])).into_bytes();
        stale.extend_from_slice("\x1b[H\r\x1b[7C\x1b[4B[\u{2714}]".as_bytes());
        assert_eq!(tab_screen_state(&stale, Some(3)), (None, None));
    }

    /// 2.1.346: a single-select tab — navigated to (`←`×2, `→`), seen
    /// current and unanswered on the new bar, and given its digit only.
    #[test]
    fn a_2_1_346_tab_is_navigated_to_and_gets_only_the_digit() {
        let _guard = crate::state::test_env_lock();
        let dir = std::env::temp_dir().join(format!("tinyctb-ask-tab-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let capture = dir.join("keys.bin");
        // The stub's bar does not move: Color stays unanswered afterwards,
        // so nothing is submitted.
        let frame = ask_frame([false, false], 1, ASK_SELECT_BODY);
        let stub = live_attach_stub(&dir, &frame, &frame, &capture, 10);
        std::env::set_var("TINYCTB_TEST_ATTACH", &stub);
        let outcome = inject_option_timed_multi(
            "sess-x",
            1,
            true,
            Duration::from_millis(400),
            Duration::from_millis(120),
            Duration::from_millis(120),
            Some(MultiTab { seq: 1, total: 2 }),
            || true,
        )
        .expect("inject");
        std::env::remove_var("TINYCTB_TEST_ATTACH");
        assert_eq!(outcome, InjectOutcome::Delivered);
        assert_eq!(read_keys(&capture, 10), b"\x1b[D\x1b[D\x1b[C2".to_vec());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 2.1.346: a tab already answered at the keyboard (` ✔` after its name)
    /// gets no digit.
    #[test]
    fn a_2_1_346_tab_answered_at_the_keyboard_gets_no_digit() {
        let _guard = crate::state::test_env_lock();
        let dir = std::env::temp_dir().join(format!("tinyctb-ask-done-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let capture = dir.join("keys.bin");
        let frame = ask_frame([false, true], 1, ASK_SELECT_BODY);
        let stub = live_attach_stub(&dir, &frame, &frame, &capture, 10);
        std::env::set_var("TINYCTB_TEST_ATTACH", &stub);
        let outcome = inject_option_timed_multi(
            "sess-x",
            1,
            true,
            Duration::from_millis(400),
            Duration::from_millis(120),
            Duration::from_millis(120),
            Some(MultiTab { seq: 1, total: 2 }),
            || true,
        )
        .expect("inject");
        std::env::remove_var("TINYCTB_TEST_ATTACH");
        assert_eq!(outcome, InjectOutcome::Unreachable);
        let keys = read_keys(&capture, 10);
        assert!(
            keys.is_empty() || keys == b"\x1b[D\x1b[D\x1b[C".to_vec(),
            "navigation only, no digit: {keys:?}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 2.1.346: a multi-select tab (the LAST unanswered one) takes one
    /// verified toggle per ticked box; the bar then reads all answered, so
    /// the batch is walked onto Submit — seen current there — and submitted.
    #[test]
    fn a_2_1_346_multi_select_tab_is_ticked_and_the_batch_submitted() {
        let _guard = crate::state::test_env_lock();
        let dir = std::env::temp_dir().join(format!("tinyctb-ask-multi-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let capture = dir.join("keys.bin");
        let stub = staged_attach_stub(
            &dir,
            &[
                // ←←→ (9 bytes) + "1"
                (ask_frame([true, false], 1, &ask_boxes_body(&[])), 10),
                (ask_frame([true, true], 1, &ask_boxes_body(&[0])), 1), // "3"
                // →→ onto Submit (it clamps there)
                (ask_frame([true, true], 1, &ask_boxes_body(&[0, 2])), 6),
                (ask_frame([true, true], 2, ASK_SUBMIT_BODY), 1), // Enter
                ("\u{25cf} Answered".to_string(), 0),
            ],
            &capture,
        );
        std::env::set_var("TINYCTB_TEST_ATTACH", &stub);
        let _ = take_enter_sent();
        let outcome = inject_tab_digits(
            "sess-x",
            &[0, 2],
            Some(3),
            true,
            Duration::from_millis(400),
            Duration::from_millis(120),
            Duration::from_millis(120),
            Some(MultiTab { seq: 1, total: 2 }),
            || true,
        )
        .expect("inject");
        std::env::remove_var("TINYCTB_TEST_ATTACH");
        assert_eq!(outcome, InjectOutcome::Delivered);
        assert!(take_enter_sent(), "the batch's Enter was pressed");
        assert_eq!(
            read_keys(&capture, 18),
            b"\x1b[D\x1b[D\x1b[C13\x1b[C\x1b[C\r".to_vec()
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 2.1.346: submit-only recovery — every tab answered, so the batch is
    /// walked onto Submit and Enter pressed; nothing else is typed. A bar of
    /// another size is not ours.
    #[test]
    fn a_2_1_346_fully_answered_dialog_is_submitted_by_the_recovery() {
        let _guard = crate::state::test_env_lock();
        let _wait = crate::state::EnvVarGuard::set("TINYCTB_TEST_ATTACH_WAIT_MS", "400");
        let dir = std::env::temp_dir().join(format!("tinyctb-ask-sub-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let capture = dir.join("keys.bin");
        let frame = ask_frame([true, true], 2, ASK_SUBMIT_BODY);
        let stub = live_attach_stub(&dir, &frame, &frame, &capture, 7);
        std::env::set_var("TINYCTB_TEST_ATTACH", &stub);
        let outcome = inject_submit_only("sess-x", 2, || true).expect("submit-only");
        std::env::remove_var("TINYCTB_TEST_ATTACH");
        assert_eq!(outcome, InjectOutcome::Delivered);
        assert_eq!(read_keys(&capture, 7), b"\x1b[C\x1b[C\r".to_vec());
        std::fs::remove_dir_all(&dir).ok();

        let dir = std::env::temp_dir().join(format!("tinyctb-ask-sub3-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let capture = dir.join("keys.bin");
        let stub = live_attach_stub(&dir, &frame, &frame, &capture, 1);
        std::env::set_var("TINYCTB_TEST_ATTACH", &stub);
        let outcome = inject_submit_only("sess-x", 3, || true).expect("submit-only");
        std::env::remove_var("TINYCTB_TEST_ATTACH");
        assert_eq!(outcome, InjectOutcome::Unreachable);
        assert!(
            read_keys(&capture, 1).is_empty(),
            "a two-tab bar is not our three-tab batch"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 2.1.346 lower-cased the select hint (`enter to select`): a single
    /// question's dialog is still found, and gets its number and Enter.
    #[test]
    fn a_2_1_346_single_select_dialog_is_found_by_its_lower_case_hint() {
        let _guard = crate::state::test_env_lock();
        let dir = std::env::temp_dir().join(format!("tinyctb-ask-lc-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let capture = dir.join("keys.bin");
        let frame = "\x1b[2J\x1b[H\u{2500}\r\x1b[2C\x1b[1B\x1b[1mAsk\x1b[22m \u{b7} Size\r 1. Small\r 2. Large\r \u{2191}/\u{2193} to navigate \u{b7} enter to select \u{b7} esc to cancel\x1b[50;1H";
        let stub = live_attach_stub(&dir, frame, "working", &capture, 2);
        std::env::set_var("TINYCTB_TEST_ATTACH", &stub);
        let outcome = inject_option_timed(
            "sess-x",
            1,
            true,
            Duration::from_millis(400),
            Duration::from_millis(120),
            Duration::from_millis(120),
            || true,
        )
        .expect("inject");
        std::env::remove_var("TINYCTB_TEST_ATTACH");
        assert_eq!(outcome, InjectOutcome::Delivered);
        assert_eq!(read_keys(&capture, 2), b"2\r".to_vec());
        std::fs::remove_dir_all(&dir).ok();
    }
    /// Sol v0.2.33 r4: the 2.1.346 bar is read by columns and by the ` ✔`
    /// after an answered tab — so only headers that can be measured, and
    /// that hold no `✔` of their own, are offered to the phone; and a bar
    /// with a character of uncertain width is not read at all.
    #[test]
    fn only_measurable_headers_are_read_off_the_2_1_346_bar() {
        for plain in [
            "Color",
            "Auth method",
            "配色 方案",
            "Sol 三轮未过",
            "2.1.346 兼容",
            "Café",
            "A→B",
            "（测试）",
        ] {
            assert!(bar_header_is_plain(plain), "{plain}");
        }
        for odd in [
            "验收 \u{2714}", // would read as answered
            "\u{2714}",
            "Cafe\u{301}",    // a combining accent: zero columns
            "Ship \u{1f680}", // emoji
            "A  B",           // two spaces: would read as two tabs
            "",
            "   ",
        ] {
            assert!(!bar_header_is_plain(odd), "{odd:?}");
        }
        // A bar that carries such a character is not read (fail closed):
        // here the second tab is `Cafe` + combining acute, then `Size`.
        let odd = "\x1b[1mAsk\x1b[7G\x1b[7m Color \x1b[16G\x1b[27m\x1b[22mCafe\u{301}\x1b[22GSize\x1b[28GSubmit\r";
        assert_eq!(ask_bar_state(odd.as_bytes()), None);
        // The same bar with the precomposed letter reads as three tabs.
        let fine = odd.replace("Cafe\u{301}", "Caf\u{e9}");
        assert_eq!(
            ask_bar_state(fine.as_bytes()),
            bar(0, 3, "\u{2610} Color", 0)
        );
    }
    /// Sol v0.2.33 r5: the conversation reprinted ABOVE the dialog is not
    /// the dialog. A task list quoted there has the shape of checkbox rows
    /// and must not be counted with the dialog's own; a `☐` and a `Submit`
    /// there must not pass for the older tab bar while a dialog drawn the
    /// newer way is on screen — even when its repaint is not whole yet.
    #[test]
    fn the_conversation_above_the_dialog_is_not_read_as_the_dialog() {
        // `1. [ ] todo` / `2. [x]`: unstyled spaces arrive as cursor jumps.
        let quoted = "\x1b[2J\x1b[H\r\x1b[1B1.\x1b[5G[\x1b[7G]\x1b[9Gtodo\r\x1b[1B2.\x1b[5G[\u{2714}]\x1b[9Gdone\r\x1b[1B\u{2190} \u{2610} old \u{2612} bar \u{2714} Submit\r\x1b[2C\x1b[1B";
        // A single multi-select dialog under it.
        let single = [
            quoted.as_bytes(),
            b"\x1b[1m",
            SINGLE_REAL_TICKED,
            b"\x1b[39m\x1b[50;1H\x1b[41;3H",
        ]
        .concat();
        assert_eq!(
            single_screen_state(&single, 3),
            Some(SingleScreen {
                on_options: true,
                on_submit: false,
                boxes: Some(set_of(&[0, 2])),
            })
        );
        // A multi-question dialog's multi-select tab under it: the bar is the
        // newer one, and only the dialog's own three rows are counted.
        let tabbed =
            ask_frame([true, false], 1, &ask_boxes_body(&[1])).replacen("\x1b[2J\x1b[H", quoted, 1);
        assert_eq!(
            tab_screen_state(tabbed.as_bytes(), Some(3)),
            (bar(1, 1, "\u{2610} Size", 1), Some(set_of(&[1])))
        );
        assert_eq!(
            tab_bar_state(tabbed.as_bytes()),
            bar(1, 1, "\u{2610} Size", 1)
        );
        // The same screen with its repaint cut short (no cursor park yet):
        // unreadable — not the `☐ old ☒ bar … Submit` quoted above.
        let cut = &tabbed.as_bytes()[..tabbed.len() - "\x1b[39m\x1b[50;1H\x1b[41;3H\n".len()];
        assert_eq!(tab_bar_state(cut), None);
        assert_eq!(tab_screen_state(cut, Some(3)), (None, None));
        // Without a dialog drawn the newer way, the quoted bar is still what
        // the older parser reads (its own rules are unchanged).
        assert!(tab_bar_state(quoted.as_bytes()).is_some());
    }
    /// v0.2.34: a bold `Ask…` in the conversation above an OLDER dialog (a
    /// bold **AskUserQuestion**, say) is not the newer dialog's opening —
    /// the `☐`/`☒` bar under it is still read. The newer drawing is known
    /// by its whole opening (rule, next line two columns in, bold `Ask`),
    /// and with it on screen an unfinished repaint still never falls back.
    #[test]
    fn a_bold_ask_in_the_conversation_does_not_hide_the_older_bar() {
        let older = format!(
            "\x1b[2J\x1b[H\r\x1b[2C\x1b[1B\x1b[1mAskUserQuestion\x1b[22m is the tool\r\x1b[2C\x1b[1B{}",
            two_tab_frame("\u{2610} Size")
        );
        assert!(!ask_style(older.as_bytes()));
        let read = tab_bar_state(older.as_bytes()).expect("the older bar");
        assert_eq!((read.answered, read.unanswered), (0, 2));
        assert_eq!(read.current.as_deref(), Some("\u{2610} Size"));
        assert_eq!(read.current_index, Some(1));
        // The newer dialog, cut before its repaint ends, with a `☐ … Submit`
        // quoted above it: unreadable, not the quoted bar.
        let newer = ask_frame([false, false], 0, ASK_SELECT_BODY).replacen(
            "\x1b[2J\x1b[H",
            "\x1b[2J\x1b[H\u{2190} \u{2610} old \u{2714} Submit\r\x1b[1B",
            1,
        );
        assert!(ask_style(newer.as_bytes()));
        let cut = &newer.as_bytes()[..newer.len() - "\x1b[39m\x1b[50;1H\x1b[41;3H\n".len()];
        assert_eq!(tab_bar_state(cut), None);
        assert_eq!(
            tab_bar_state(newer.as_bytes()),
            bar(0, 2, "\u{2610} Color", 0)
        );
        // The real opening, as captured (2.1.346).
        assert!(ask_style(
            "\u{2500}\u{2500}\r\x1b[2C\x1b[1B\x1b[1mAsk\x1b[8G\x1b[22mToppings".as_bytes()
        ));
        assert!(ask_style(
            "\u{2500}\r\x1b[2C\x1b[1B\x1b[1mAsk\x1b[22m \u{b7} Toppings".as_bytes()
        ));
    }
}
