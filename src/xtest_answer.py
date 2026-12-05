#!/usr/bin/env python3
"""tinyCTB XTEST helper: find, focus a terminal window, then type an option + Return.

Small steps, invoked separately so the CALLER can re-check the DB row between
every one of them (the answer may be given at the keyboard at any time).

<mark> is a one-off title the caller has just written through the asking
session's OWN pts (`OSC 2`). Only the session's terminal window — with the
session's tab in front — can show it, so it is the window's identity: `find`
locates the window by it, and every later step refuses to act unless the
window STILL shows it. Nothing remembered from the desktop decides where keys
go (a window captured from "whatever was active" once was another session's
terminal, and the keys went there — 2026-10-09).

  xtest_answer.py find <mark>
      Print the id of the ONE terminal window whose title is exactly <mark>,
      waiting up to ~1.5s for the terminal to apply it. None, or more than one:
      print nothing, exit 4 / 5.

  xtest_answer.py focus  <x_window_id> <mark>
      Send an EWMH `_NET_ACTIVE_WINDOW` ClientMessage with source=2 (which Mutter
      honours as a direct user request) and a REAL server timestamp, and wait up
      to ~3s for the focus to land — `_NET_ACTIVE_WINDOW` naming the window AND
      the server's real input focus inside it (they can disagree, 2026-12-05).
      The only slow step; sends no keys.

      The timestamp matters: Mutter only switches WORKSPACE for an activation
      that carries a real timestamp (`allow_workspace_switch = timestamp != 0`).
      With `CurrentTime` (0) a window on another workspace is never focused — it
      merely gets `_NET_WM_STATE_DEMANDS_ATTENTION` — and this step used to fail
      with 4 whenever the session's terminal sat on a workspace other than the
      current one (real machine, 2026-10-08). The timestamp comes from a
      PropertyNotify round-trip on a private, unmapped window of our own; if that
      cannot be had, `CurrentTime` is still sent (the same-workspace case keeps
      working). The wait is generous because a workspace switch animates, and
      under load the focus was seen to land after more than 2s. Total: one X
      round-trip for the timestamp plus at most 3s of polling (monotonic clock).

  xtest_answer.py digits <x_window_id> <mark> <digits>
      Type the option digit(s). Never waits, never re-focuses: if the window is
      not the active one right now, or no longer shows <mark>, nothing is typed
      (exit 4 / 6). Both are re-checked before EVERY key.

  xtest_answer.py enter  <x_window_id> <mark>
      Type Return — the one key that SUBMITS — under the same rule.

  xtest_answer.py batch  <x_window_id> <mark> <tokens>
      A multi-question batch's WHOLE pass in one process, so the physical-key
      fence (below) is continuous from before the caller's claim to after the
      Return. Line protocol on stdin/stdout:
        helper: subscribes to raw key presses, validates window + mark,
                prints `ready`
        caller: claims the batch rows, then sends `go` (or `abort`)
        helper: types the tokens (as `keys`), prints `typed`
        caller: re-checks the rows, then sends `enter` (or `abort`)
        helper: presses Return under the same per-key rule
      ANY physical key press seen at any point after the subscription stops
      it: before the first key nothing is typed; after it, no Return.
      Exit: 0 Return sent; 4 / 6 / 3 / 1 refused before any key (nothing
      typed); 10 caller aborted before `go` (nothing typed); 7 the pass may
      be partly typed (error / focus / mark), no Return; 11 typed, caller
      aborted the Return; 12 typed, Return refused (focus or mark gone).
      A PHYSICAL key (the PC answering — 电脑优先) has codes of its own so
      the caller can record it: 13 seen before the first key (nothing
      typed); 14 seen mid-pass or after the last key (maybe typed, no
      Return); 15 seen right before the Return (typed, no Return).

  xtest_answer.py watch -
      A physical-key fence for a caller that types by other means (a fork's
      `claude attach` pty): subscribes to raw key presses, prints `ready`,
      then answers each `check` line on stdin with `clean` or `pressed`
      (sticky: once a physical key was seen, always `pressed`). Exits on EOF.
      No XInput2: exit 1 before `ready`.

  xtest_answer.py release <digits>
      Best-effort KeyRelease of those digit keys, Return and Left/Right, nothing else. The
      caller runs it after it had to KILL a key step at its deadline, which may
      have left a key pressed (an auto-repeating key would keep typing).

A window is a terminal iff its WM_CLASS contains b"term" (case-insensitively:
gnome-terminal, xterm, terminator, …). Both phases re-check it so keys never
land in whatever replaced the window.

Assumptions (documented as accepted limits): a SINGLE X display (capture and
inject use the same $DISPLAY), and a US-style layout where option digits are
unshifted. Multi-display or shifted-digit layouts fall outside this helper.

Exit codes:
  0  ok (find: printed the window; focus: focused and still marked; keys: EVERY
     key pressed and released)
  2  bad arguments / no keycode for a required keysym
  3  the window is gone or is no longer a terminal
  4  the window is not the active one (focus: not in time; keys: right now);
     find: no window shows the mark in time
  5  find: more than one window shows the mark
  6  the window no longer shows the mark (focus: at any point of its wait)
  7  keys: at least one key MAY have gone out, but not the whole sequence
     cleanly (focus / mark lost after it, or an error after a press) — never
     retry, never follow with Return; any key left down is released first
  1  any other failure before the first key (no Xlib, no XTEST, …)

Whoever answers first wins: the caller only types after re-confirming the row is
still open, and the fork's own tool result is recorded authoritatively by the
PostToolUse hook — these keystrokes never finalise an answer themselves.
"""

import sys
import time


def _is_terminal(win, WC, X):
    wc = win.get_full_property(WC, X.AnyPropertyType)
    val = bytes(wc.value) if wc and wc.value else b""
    return b"term" in val.lower()


def _shows_mark(d, win, X, mark):
    """True iff the window's title is exactly `mark` (EWMH name, else WM_NAME)."""
    want = mark.encode("utf-8")
    for name in ("_NET_WM_NAME", "WM_NAME"):
        p = win.get_full_property(d.intern_atom(name), X.AnyPropertyType)
        if p is not None:
            val = p.value
            raw = val.encode("utf-8") if isinstance(val, str) else bytes(val)
            return raw == want
    return False


def _focus_in(d, target):
    """True iff the X server's REAL keyboard focus is `target` or inside it.

    `_NET_ACTIVE_WINDOW` is only what the window manager last announced; XTEST
    keys go wherever the server's input focus actually is. The two were seen
    to disagree on the real machine (2026-12-05: the property named Chrome
    while the focus sat in a terminal), and a pass judged by the property
    alone typed a whole batch into somewhere else. Focus `None`/`PointerRoot`
    (ints) or a window outside `target` reads as not focused — the WM's
    frame included (Sol v0.2.30 r1): keys sent to a frame need not reach the
    terminal, so a frame focus refuses (visible, retryable) rather than type
    blind.
    """
    try:
        w = d.get_input_focus().focus
        root_id = d.screen().root.id
        for _ in range(64):
            if isinstance(w, int) or w is None or w.id == root_id:
                return False
            if w.id == target:
                return True
            w = w.query_tree().parent
    except Exception:
        return False
    return False


def do_find(mark):
    from Xlib import display, X

    d = display.Display()
    root = d.screen().root
    CL = d.intern_atom("_NET_CLIENT_LIST")
    WC = d.intern_atom("WM_CLASS")

    def marked():
        p = root.get_full_property(CL, X.AnyPropertyType)
        found = []
        for wid in (int(w) for w in p.value) if p and p.value else []:
            try:
                win = d.create_resource_object("window", wid)
                if _is_terminal(win, WC, X) and _shows_mark(d, win, X, mark):
                    found.append(wid)
            except Exception:
                continue  # a window that vanished mid-scan is not ours
        return found

    deadline = time.monotonic() + 1.5
    while True:
        found = marked()
        if len(found) == 1:
            sys.stdout.write(str(found[0]))
            sys.stdout.flush()
            return 0
        if len(found) > 1:
            return 5
        if time.monotonic() >= deadline:
            return 4
        time.sleep(0.03)


def do_focus(target, mark):
    from Xlib import display, X, protocol

    d = display.Display()
    root = d.screen().root
    CL = d.intern_atom("_NET_CLIENT_LIST")
    AW = d.intern_atom("_NET_ACTIVE_WINDOW")
    WC = d.intern_atom("WM_CLASS")

    def clients():
        p = root.get_full_property(CL, X.AnyPropertyType)
        return [int(w) for w in p.value] if p and p.value else []

    def active():
        p = root.get_full_property(AW, X.AnyPropertyType)
        aw = int(p.value[0]) if p and p.value else None
        # Active only when the server's real focus agrees (see `_focus_in`).
        return aw if aw == target and _focus_in(d, target) else None

    if target not in clients():
        return 3
    win = d.create_resource_object("window", target)
    if not _is_terminal(win, WC, X):
        return 3
    if not _shows_mark(d, win, X, mark):
        return 6

    def activate(timestamp):
        # data.l[0]=2: source is a pager / direct user action; l[1]: a real
        # server timestamp so the WM may switch workspace (see the module doc).
        ev = protocol.event.ClientMessage(
            window=win, client_type=AW, data=(32, [2, timestamp, 0, 0, 0])
        )
        root.send_event(
            ev, event_mask=X.SubstructureRedirectMask | X.SubstructureNotifyMask
        )
        d.flush()

    def wait_active(seconds):
        # The mark is re-read on EVERY poll and once more on success: another
        # tab brought to the front during the wait retitles the window, and
        # focusing it then would be focusing someone else's tab.
        deadline = time.monotonic() + seconds
        while True:
            if not _shows_mark(d, win, X, mark):
                return 6
            if active() == target:
                return 0 if _shows_mark(d, win, X, mark) else 6
            if time.monotonic() >= deadline:
                return 4
            time.sleep(0.05)

    activate(_server_time(d, root, X))
    return wait_active(3.0)


def _server_time(d, root, X):
    """A real X server timestamp, or `CurrentTime` (0) if none can be had.

    The server stamps a PropertyNotify with its own time: change a property on
    a private, never-mapped window of ours and read the time off the event.
    Nothing else on the display is touched.

    `sync()` is a full round-trip (GetInputFocus): the server generates the
    PropertyNotify before that reply, and the client reads the event into its
    queue on the way to the reply. So once `sync()` returns the event is already
    queued; draining the queue never waits.
    """
    try:
        w = root.create_window(
            0, 0, 1, 1, 0, X.CopyFromParent, X.InputOutput, X.CopyFromParent,
            event_mask=X.PropertyChangeMask,
        )
    except Exception:
        return X.CurrentTime
    try:
        prop = d.intern_atom("_TINYCTB_TIME")
        w.change_property(prop, d.intern_atom("STRING"), 8, b"t")
        d.sync()
        # Only OUR property's NewValue counts: destroying a window queues a
        # PropertyDelete for it, and X reuses a freed window id, so a stale
        # event from an earlier call on the same connection would otherwise
        # match. Take the newest match.
        stamp = X.CurrentTime
        while d.pending_events():
            ev = d.next_event()
            if (
                ev.type == X.PropertyNotify
                and ev.window.id == w.id
                and ev.atom == prop
                and ev.state == X.PropertyNewValue
            ):
                stamp = max(stamp, ev.time)
        return stamp
    except Exception:
        return X.CurrentTime
    finally:
        try:
            w.destroy()
            d.flush()
        except Exception:
            pass


def _open(target, mark):
    """Connect and validate: returns (d, X, active, marked) or an exit code."""
    from Xlib import display, X

    d = display.Display()
    root = d.screen().root
    CL = d.intern_atom("_NET_CLIENT_LIST")
    AW = d.intern_atom("_NET_ACTIVE_WINDOW")
    WC = d.intern_atom("WM_CLASS")
    p = root.get_full_property(CL, X.AnyPropertyType)
    clients = [int(w) for w in p.value] if p and p.value else []
    # The window must still exist AND still be a terminal, or the keystrokes
    # would land in whatever took its place.
    if target not in clients:
        return 3
    win = d.create_resource_object("window", target)
    if not _is_terminal(win, WC, X):
        return 3

    def active():
        q = root.get_full_property(AW, X.AnyPropertyType)
        aw = int(q.value[0]) if q and q.value else None
        # Every key's check: the WM's word AND the server's real focus.
        return aw if aw == target and _focus_in(d, target) else None

    def marked():
        return _shows_mark(d, win, X, mark)

    return d, X, active, marked


def _physical_key_watch(d):
    """Start watching for PHYSICAL key presses; returns `pressed()`.

    Selects XInput2 raw key presses on the root window for every master
    device. Our own XTEST keys arrive too, but their SOURCE is an XTEST slave
    device ("Virtual core XTEST keyboard"), so they are told apart. Raw event
    payload (after the generic header): deviceid u16, time u32, detail u32,
    sourceid u16 — read straight off the bytes (python-xlib does not parse
    raw events). If XInput2 is unavailable, returns None: no fence, the
    caller types as before.
    """
    import struct

    from Xlib.ext import xinput

    try:
        if not d.has_extension("XInputExtension"):
            return None
        xtest_ids = set()
        for dev in d.xinput_query_device(xinput.AllDevices).devices:
            name = dev.name if isinstance(dev.name, bytes) else str(dev.name).encode()
            if b"XTEST" in name:
                xtest_ids.add(dev.deviceid)
        d.screen().root.xinput_select_events(
            [(xinput.AllMasterDevices, xinput.RawKeyPressMask)]
        )
        d.sync()
        # NOT drained: raw events are only delivered after the selection, so
        # anything already queued is a real key press made since — keep it.
    except Exception:
        return None

    def pressed():
        d.sync()
        hit = False
        while d.pending_events():
            ev = d.next_event()
            if getattr(ev, "evtype", None) != xinput.RawKeyPress:
                continue
            data = bytes(getattr(ev, "data", b"") or b"")
            if len(data) < 12:
                hit = True  # unreadable: assume a person
                continue
            _dev, _time, _detail, source = struct.unpack_from("=HIIH", data, 0)
            if source not in xtest_ids:
                hit = True
        return hit

    return pressed


def do_keys(target, mark, keysyms):
    """Send `keysyms` to the focused window, which MUST be `target` showing `mark`.

    XTEST fake_input has no target-window argument — it types into whatever
    holds the keyboard focus. So this never waits and never re-focuses: the
    caller focused the window in the `focus` phase and re-checked its own
    authorization since; if the window is not active NOW (4), or no longer
    shows the mark — another tab came to the front, the session retitled — (6),
    nothing more is typed and the caller decides. Both are re-checked before
    EVERY key.

    NO keyboard grab, deliberately: an active XGrabKeyboard delivers key events
    — XTEST's synthetic ones included — to the GRABBING client (this script),
    not to the terminal that owns the window, so it would swallow these keys.

    Returns 0 only when EVERY key was pressed and released; 7 once any key
    MAY have reached the server without the whole sequence completing (a
    later failure must not read as "nothing typed / retryable" — a retry would
    type again — nor as success, which would let a Return submit a prefix);
    and 4 / 6 / 1 only when NO key was sent. A key left down by an error is
    released before returning.
    """
    from Xlib.ext import xtest

    opened = _open(target, mark)
    if isinstance(opened, int):
        return opened
    d, X, active, marked = opened
    # Validate every keycode BEFORE emitting any key. NOTE: digits are typed by
    # their UNSHIFTED keycode — a US-style-layout assumption of this deployment.
    keycodes = [d.keysym_to_keycode(ks) for ks in keysyms]
    if any(kc == 0 for kc in keycodes):
        return 2
    started = False
    down = None
    try:
        for kc in keycodes:
            if active() != target:
                return 7 if started else 4
            if not marked():
                return 7 if started else 6
            # Flagged BEFORE the request: a raise inside fake_input may still
            # have queued the press.
            started = True
            down = kc
            xtest.fake_input(d, X.KeyPress, kc)
            d.sync()
            time.sleep(0.05)
            xtest.fake_input(d, X.KeyRelease, kc)
            d.sync()
            down = None
            time.sleep(0.05)
        return 0
    except Exception:
        return 7 if started else 1
    finally:
        if down is not None:
            try:
                xtest.fake_input(d, X.KeyRelease, down)
                d.sync()
            except Exception:
                pass


def do_batch(target, mark, keysyms):
    """The `batch` step: one process, one continuous physical-key fence."""
    from Xlib.ext import xtest

    opened = _open(target, mark)
    if isinstance(opened, int):
        return opened
    d, X, active, marked = opened
    keycodes = [d.keysym_to_keycode(ks) for ks in keysyms]
    from Xlib import XK

    enter_kc = d.keysym_to_keycode(XK.XK_Return)
    if any(kc == 0 for kc in keycodes) or enter_kc == 0:
        return 2
    person = _physical_key_watch(d)
    if person is None:
        # No XInput2: without the fence this pass is not safe to type blind.
        return 1
    if active() != target:
        return 4
    if not marked():
        return 6

    def say(word):
        sys.stdout.write(word + "\n")
        sys.stdout.flush()

    def hear():
        line = sys.stdin.readline()
        return line.strip()

    say("ready")
    if hear() != "go":
        return 10
    started = False
    down = None
    try:
        for kc in keycodes:
            if active() != target or not marked():
                return 7 if started else 4
            # The physical-key check is the LAST thing before the press: the
            # gap to a PC key is one X round-trip (an accepted residual — X11
            # has no atomic check-and-type).
            if person():
                return 14 if started else 13
            started = True
            down = kc
            xtest.fake_input(d, X.KeyPress, kc)
            d.sync()
            time.sleep(0.05)
            xtest.fake_input(d, X.KeyRelease, kc)
            d.sync()
            down = None
            time.sleep(0.25)
        if person():
            return 14
        say("typed")
        if hear() != "enter":
            return 11
        if active() != target or not marked():
            return 12
        if person():
            return 15
        down = enter_kc
        xtest.fake_input(d, X.KeyPress, enter_kc)
        d.sync()
        time.sleep(0.05)
        xtest.fake_input(d, X.KeyRelease, enter_kc)
        d.sync()
        down = None
        return 0
    except Exception:
        return 7 if started else 1
    finally:
        if down is not None:
            try:
                xtest.fake_input(d, X.KeyRelease, down)
                d.sync()
            except Exception:
                pass


def do_watch():
    from Xlib import display

    d = display.Display()
    person = _physical_key_watch(d)
    if person is None:
        return 1
    sys.stdout.write("ready\n")
    sys.stdout.flush()
    seen = False
    while True:
        line = sys.stdin.readline()
        if not line:
            return 0
        if line.strip() != "check":
            continue
        seen = seen or person()
        sys.stdout.write("pressed\n" if seen else "clean\n")
        sys.stdout.flush()


def _tokens_to_keysyms(raw):
    from Xlib import XK

    keysyms = []
    for token in raw.split(","):
        if token == "L":
            keysyms.append(XK.XK_Left)
        elif token == "R":
            keysyms.append(XK.XK_Right)
        elif len(token) == 1 and token in "123456789":
            keysyms.append(XK.string_to_keysym(token))
        else:
            return None
    return keysyms or None


def do_release(keysyms):
    """KeyRelease each keysym's key; releasing a key that is up is a no-op."""
    from Xlib import display, X
    from Xlib.ext import xtest

    d = display.Display()
    for ks in keysyms:
        kc = d.keysym_to_keycode(ks)
        if kc:
            xtest.fake_input(d, X.KeyRelease, kc)
    d.sync()
    return 0


def main(argv):
    if len(argv) < 3:
        return 2
    mode = argv[1]
    if mode == "watch" and len(argv) == 3:
        try:
            return do_watch()
        except Exception:
            return 1
    try:
        if mode == "find" and len(argv) == 3:
            return do_find(argv[2]) if argv[2] else 2
        if mode == "release" and len(argv) == 3:
            if not argv[2] or not all(ch.isdigit() for ch in argv[2]):
                return 2
            from Xlib import XK

            return do_release(
                [XK.string_to_keysym(ch) for ch in argv[2]]
                + [XK.XK_Return, XK.XK_Left, XK.XK_Right]
            )
        if len(argv) < 4 or not argv[3]:
            return 2
        target = int(argv[2])
        mark = argv[3]
    except Exception:
        return 2
    try:
        from Xlib import XK

        if mode == "focus" and len(argv) == 4:
            return do_focus(target, mark)
        if mode == "digits" and len(argv) == 5:
            digits = argv[4]
            if not digits or not all(ch.isdigit() for ch in digits):
                return 2
            return do_keys(target, mark, [XK.string_to_keysym(ch) for ch in digits])
        if mode == "batch" and len(argv) == 5:
            keysyms = _tokens_to_keysyms(argv[4])
            if keysyms is None:
                return 2
            return do_batch(target, mark, keysyms)
        if mode == "enter" and len(argv) == 4:
            return do_keys(target, mark, [XK.XK_Return])
        return 2
    except Exception:
        return 1


if __name__ == "__main__":
    sys.exit(main(sys.argv))
