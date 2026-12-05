"""The attach data plane, end to end against a real `roost-session`.

`test_session.py` proves the daemon serves the control plane headlessly.
This module proves the other half: that a client with no UI can negotiate
an attach and receive one tab's terminal over the binary data plane —
snapshot, live PTY frames, exit — with the fence and resume rules the
protocol promises.

Everything here drives a REAL daemon over a real Unix socket (see
`session.py` for the per-test profile isolation) and speaks the wire
through `dataplane.py`. Nothing decodes a GHOSTSNP snapshot: record tags
are scanned for ordering, and the semantic decode proof lives in the
Rust integration client (`crates/roost-session/tests/
attach_stream_test.rs`) so there is exactly one implementation of the
format.

The daemon runs with `ROOST_TEST_MODE=1` throughout, because the seeding
the fence and perf cases need is `tab.feed_pty_bytes` — bytes injected
into a tab's drain are indistinguishable from a busy child's, and they
make "2000 lines of scrollback" a deterministic setup instead of a race
with a shell.

Condition waits only. The one exception is deliberate and marked at its
call site: a soak's non-reading window is a *duration under test*, not
synchronization.
"""

from __future__ import annotations

import base64
import os
import re
import signal
import statistics
import subprocess
import threading
import time

import dataplane
import pytest
import session as sessionlib
from client import Roost, RoostError, scaled_timeout
from dataplane import DataPlane
from eventstream import EventStream
from test_session_effects import clear_notification, theme

pytestmark = pytest.mark.session_daemon


# The attach geometry every test uses. Tabs are opened at this size so
# a taking handshake's resize is a no-op and a snapshot is encoded at
# the same geometry its content was laid out at.
COLS, ROWS = 80, 24

# The geometry the `vt` terminator cases need, mirroring
# `attach_stream_test.rs`'s fixture: wide enough and long enough that the
# payload outgrows both a 64 KiB SNAP frame and the socket's send buffer,
# so the forwarder is provably still inside the payload when one of those
# cases seeds a tee record. `WIDE_LINES` is the server terminal's own
# retention — as much history as any payload can carry.
WIDE_COLS = 560
WIDE_LINES = 2000

# What a client whose libghostty pin differs from the session's puts on
# the wire. Shaped like a build string, impossible to mistake for one.
SKEWED_BUILD = "ghostty-0000000000000000+fake.plan053"

# `roost_ipc::messages::MAX_DUMP_SCROLLBACK`. Restated rather than
# imported, like every other wire constant here: a change to it fails a
# case instead of being absorbed.
MAX_DUMP_SCROLLBACK = 10_000

# `ROOST_TEST_TIMEOUT_SCALE`-relative budgets from plan 036 D9. The
# concurrent budget is the single-attach one doubled — the plan's
# "budget ×2" — stated once here rather than multiplied at the assertion.
READY_BUDGET = 0.5
CONCURRENT_READY_BUDGET = READY_BUDGET * 2
RSS_CEILING_MB = 500.0
# The dump-hammer thread has to actually be hammering for the "under
# load" samples to mean anything.
MIN_LOADER_DUMPS = 16


# ---------------------------------------------------------------------------
# Fixtures + the common prologue
# ---------------------------------------------------------------------------


@pytest.fixture
def env():
    made = sessionlib.make_env()
    try:
        yield made
    finally:
        made.teardown()


def started(env, **overrides) -> sessionlib.Launch:
    """Daemonize a session in test mode and assert it came up."""
    launch = env.start_daemonized(ROOST_TEST_MODE="1", **overrides)
    assert launch.returncode == 0, f"start failed: {launch.stdout!r} / {launch.stderr!r}"
    assert launch.verdict.kind == "ready", launch.verdict
    env.wait_answering()
    return launch


def first_project(client: Roost) -> int:
    return int(client.list()[0]["id"])


# ---------------------------------------------------------------------------
# Handshake helpers
# ---------------------------------------------------------------------------


def dial(
    env,
    client: Roost,
    tab_id: int,
    cols: int = COLS,
    rows: int = ROWS,
    *,
    kinds: list[str] | None = None,
    kind: str = dataplane.GHOSTTY_SNAPSHOT,
    libghostty_build: str | None = None,
    session_id: str | None = None,
    take: bool = True,
    socket_path=None,
    **handshake,
) -> tuple[DataPlane, dataplane.Reply]:
    """Open a data connection and run the handshake for `tab_id`.

    `socket_path` defaults to the session's own socket; the ssh lane
    hands it a bridge path instead, which is the whole of what that lane
    changes.

    `session_id` and `libghostty_build` default to whatever the session
    says they are: both are the server's to state, and a literal here
    would have to be updated every time `third_party/ghostty` moves. The
    mismatch cases override them on purpose.

    `kind` is what the connection reads the payload as and `kinds` is
    what it offers; they default to each other because most cases offer
    exactly the one they expect.

    `take` defaults to what an explicit tab switch says; a case about
    watching passes `take=False`. On a tab nobody owns the two are the
    same, which is every tab these cases open.
    """
    who = client.call("session.identify")
    conn = DataPlane(env.socket if socket_path is None else socket_path, kind=kind)
    reply = conn.attach(
        tab_id,
        who["session_id"] if session_id is None else session_id,
        who["libghostty_build"] if libghostty_build is None else libghostty_build,
        kinds=kinds if kinds is not None else [kind],
        cols=cols,
        rows=rows,
        take=take,
        **handshake,
    )
    return conn, reply


def negotiated(env, client: Roost, tab_id: int, **kw) -> dataplane.Reply:
    """Dial, keep the reply, drop the connection.

    For the negotiation matrix, where which kind — or which refusal —
    came back is the whole assertion and nothing is read off the wire.
    The connection is opened as [`dataplane.ANY_KIND`] so the reply's
    own kind is the test's to assert rather than the helper's — which
    is also why `kinds` defaults here rather than to that sentinel:
    `ANY_KIND` describes what this connection will read, and offering it
    on the wire would be asking for a payload kind nobody serves.
    """
    kw.setdefault("kinds", [dataplane.GHOSTTY_SNAPSHOT])
    conn, reply = dial(env, client, tab_id, kind=dataplane.ANY_KIND, **kw)
    conn.close()
    return reply


def attached(
    env, client: Roost, tab_id: int
) -> tuple[DataPlane, dataplane.Reply]:
    """The whole happy prologue: dial, accepted handshake."""
    return attached_as(env, client, tab_id, dataplane.GHOSTTY_SNAPSHOT)


def attached_as(
    env,
    client: Roost,
    tab_id: int,
    kind: str,
    cols: int = COLS,
    rows: int = ROWS,
    *,
    take: bool = True,
) -> tuple[DataPlane, dataplane.Reply]:
    """The same prologue, offering exactly one kind.

    One kind on purpose: the negotiation then has nothing to choose
    between, so the stream under test is the one the case names.
    """
    conn, reply = dial(env, client, tab_id, cols=cols, rows=rows, kind=kind, take=take)
    assert reply.ok, (reply.code, reply.message)
    return conn, reply


# ---------------------------------------------------------------------------
# Tabs
# ---------------------------------------------------------------------------


def open_tab(client: Roost, project: int, cwd, argv: list[str], title: str = "") -> int:
    return client.open_tab(
        project, cwd=str(cwd), title=title, cols=COLS, rows=ROWS, argv=argv
    )


def quiet_tab(client: Roost, project: int, cwd) -> int:
    """A tab parked on a child that never writes anything. `exec` keeps
    the pid so the session's reap accounts for exactly one process, and
    `sleep` takes the default SIGHUP action."""
    return open_tab(client, project, cwd, ["/bin/sh", "-c", "exec sleep 300"])


#: What [`echoing_tab`]'s child announces once it is copying input back.
CHILD_UP = b"CHILD_UP"


def echoing_tab(client: Roost, project: int, cwd) -> int:
    """A tab whose child copies every byte it is given back out.

    `stty raw -echo` first, so nothing that comes back can be the line
    discipline's echo: a marker on the stream is a marker `cat` read and
    wrote, which is the only way to tell "the child got it" from "the
    tty saw it". The one-byte `dd` in front of the announcement is the
    fence — [`CHILD_UP`] cannot be emitted before somebody types, and
    nobody can type before they are attached, so no attach can open too
    late to see it.
    """
    return open_tab(
        client,
        project,
        cwd,
        [
            "/bin/sh",
            "-c",
            "stty raw -echo; dd bs=1 count=1 >/dev/null 2>&1; "
            f"echo {CHILD_UP.decode()}; exec cat",
        ],
    )


def flooding_tab(client: Roost, project: int, cwd) -> int:
    """A `yes`-style producer: a builtin `echo` in a shell loop, so it
    forks nothing and floods at memory speed."""
    return open_tab(client, project, cwd, ["/bin/sh", "-c", "while :; do echo spam; done"])


def sized_tab(client: Roost, project: int, cwd, cols: int, argv: list[str]) -> int:
    """A tab at an explicit width, opened and confirmed at that size.

    The width has to be settled before anything is seeded: content laid
    out at one geometry and attached at another would be compared across
    a reflow.
    """
    tab = client.open_tab(
        project, cwd=str(cwd), title="", cols=cols, rows=ROWS, argv=argv
    )
    def geometry() -> tuple[int, int]:
        dumped = client.dump(tab)
        return dumped["cols"], dumped["rows"]

    sessionlib.wait_until(
        lambda: geometry() == (cols, ROWS), 30.0, f"tab {tab} to settle at {cols}x{ROWS}"
    )
    return tab


def seed_bytes(lines: int, prefix: str = "seed") -> bytes:
    body = "x" * 40
    return "".join(f"{prefix}-{i:04d} {body}\r\n" for i in range(lines)).encode()


def wide_seed_bytes(lines: int) -> bytes:
    """A seed whose rows nearly fill [`WIDE_COLS`], so the payload's size
    is a function of the geometry rather than of what happens to be on
    the screen. One SGR run per row keeps it representative — and makes
    the row accounting read past real escape sequences rather than plain
    text. One column short of the width: a row reaching the last column
    leaves the cursor pending-wrap and the next row soft-wraps into it.
    """
    width = WIDE_COLS - 1
    rows = []
    for index in range(1, lines + 1):
        head = f"line {index:04d} "
        rows.append(f"\x1b[36m{head}{'w' * (width - len(head))}\x1b[0m\r\n")
    rows.append("\x1b[35mWIDE_FENCE\x1b[0m\r\n")
    return "".join(rows).encode()


def seed(client: Roost, tab_id: int, data: bytes, chunk: int = 32 * 1024) -> None:
    """Inject bytes into the tab's drain, split into JSON-comfortable
    chunks (the payload is base64, so a whole 2000-line seed in one
    request would be a needlessly large frame)."""
    for at in range(0, len(data), chunk):
        client.tab_feed_pty_bytes(tab_id, data[at : at + chunk])


def wait_dump_contains(client: Roost, tab_id: int, needle: str, timeout: float = 30.0) -> None:
    """Quiesce on content, not on a clock: the seed has landed when the
    server's own terminal shows its last line."""
    sessionlib.wait_until(
        lambda: needle in client.dump_text(tab_id),
        timeout,
        f"tab {tab_id} to show {needle!r}",
    )


def tab_ids(client: Roost) -> set[int]:
    return {int(tab["id"]) for tab in client.tabs()}


def rss_mb(pid: int) -> float:
    """Resident size of a pid, in MB. `ps -o rss=` reports KiB on both
    macOS and Linux, and psutil is not in the test dependency group."""
    result = subprocess.run(
        ["ps", "-o", "rss=", "-p", str(pid)], capture_output=True, text=True, check=False
    )
    raw = result.stdout.strip()
    return int(raw) / 1024.0 if raw.isdigit() else 0.0


def pty_payload(frames) -> bytes:
    return b"".join(
        frame.pty()[1] for frame in frames if frame.frame_type == dataplane.FRAME_PTY
    )


def wait_for_bytes(
    conn: DataPlane, seen: bytearray, *markers: bytes, timeout: float = 30.0
) -> None:
    """Read `conn` until every marker has landed in `seen`.

    The accumulator belongs to the caller so several waits on one
    connection compose: bytes read while waiting for the first marker
    are still there when the second is asked for, which is what makes
    "both connections saw both markers" four ordinary waits instead of
    one lucky interleaving. It also means a marker already in hand
    returns without reading — [`DataPlane.read_frames_until`] always
    consumes a frame first, and there may be no frame left to consume.
    """

    def landed(frame) -> bool:
        if frame.frame_type == dataplane.FRAME_PTY:
            seen.extend(frame.pty()[1])
        return all(marker in seen for marker in markers)

    if all(marker in seen for marker in markers):
        return
    conn.read_frames_until(
        landed,
        timeout=timeout,
        what=" and ".join(marker.decode() for marker in markers),
    )


# ---------------------------------------------------------------------------
# 1. Every connection is symmetric
# ---------------------------------------------------------------------------


def test_a_second_client_changes_nothing_for_the_first(env):
    """A second client arriving takes nothing away from the first.

    Every op that touches the session's settings, its files or its
    terminal is run by client A *after* client B has connected, and every
    one of them succeeds. That is symmetry read from outside.

    Run in one case rather than six, because the failure mode being
    guarded is shared: a single surviving gate would make some arbitrary
    subset of a working window read-only, and which subset is exactly
    what a user cannot diagnose. `set_agent_hooks` writes nothing since
    DL-38, but an older client still sends it, so it is still a leg; the
    agent jail keeps the session's own startup retire inside its root.
    """
    jail = env.jail_agents()
    started(env, ROOST_AGENT_HOOKS_FORCE="1")

    with env.client() as first, env.client() as second:
        project = first_project(first)
        tab = quiet_tab(first, project, env.launch_cwd)

        # Client B, doing the loudest thing the wire still carries: it
        # reads the session and answers a notification on the same tab.
        second.tabs()
        second.notify(tab, "from the second client")
        assert clear_notification(second, tab) is True

        first.call("session.set_theme", {"osc_colors": theme()})
        wired = first.call(
            "session.set_agent_hooks",
            {
                "agents": list(sessionlib.agent_jail.INSTALLABLE_AGENTS),
                "client": "roosttest",
            },
        )
        assert wired["errors"] == [] and wired["wired"] == [], wired
        assert not jail.record.exists(), wired

        landed = first.call(
            "session.put_file",
            {"name": "note.txt", "data": base64.b64encode(b"hi").decode()},
        )
        assert landed["bytes"] == 2, landed

        first.notify(tab, "and from the first")
        assert clear_notification(first, tab) is True

        conn, reply = attached(env, first, tab)
        assert reply.ok, reply.raw
        conn.read_until_ready()
        conn.close()

        first.send(tab, b"\n")

    env.stop_over_the_wire()


# ---------------------------------------------------------------------------
# 1b. Many clients on one tab, and the size owner sizes it
# ---------------------------------------------------------------------------


def test_two_clients_attached_to_one_tab_both_see_output_and_both_type(env):
    """A tab serves every same-UID client that asks for it (plan 057, R15).

    This is the shape the product is for — started on the desktop,
    picked up on the phone, both left open.

    Three things at once, because they are one behaviour: both
    connections are still live after the second attach, output fans out
    to both, and input from either reaches the child. The input here asks
    nothing of the tab's size, so the second client — which only watches
    — leaves the tab at the first one's.
    """
    started(env)

    with env.client() as desktop, env.client() as phone:
        project = first_project(desktop)
        tab = echoing_tab(desktop, project, env.launch_cwd)

        first, _reply = attached(env, desktop, tab)
        first.read_until_ready()
        second, _reply = attached_as(
            env, phone, tab, dataplane.GHOSTTY_SNAPSHOT, cols=60, rows=20, take=False
        )
        second.read_until_ready()

        # One child, so one announcement — and it goes to both.
        on_first, on_second = bytearray(), bytearray()
        first.send_input(b"\n", take=dataplane.TAKE_NONE)
        wait_for_bytes(first, on_first, CHILD_UP)
        wait_for_bytes(second, on_second, CHILD_UP)

        # Distinct markers: what comes back names which connection typed
        # it, so "both typed" cannot be one write counted twice.
        first.send_input(b"DESKTOP_TYPED\n", take=dataplane.TAKE_NONE)
        second.send_input(b"PHONE_TYPED\n", take=dataplane.TAKE_NONE)
        for conn, seen in ((first, on_first), (second, on_second)):
            wait_for_bytes(conn, seen, b"DESKTOP_TYPED", b"PHONE_TYPED")
        dumped = desktop.dump(tab)
        assert (dumped["cols"], dumped["rows"]) == (COLS, ROWS), dumped

        first.close()
        second.close()

    env.stop_over_the_wire()



def test_watching_never_sizes_the_tab_and_deliberate_interaction_takes_it(env):
    """The tab is the size of its owner, and only deliberate interaction
    takes it (plan 084, which replaces plan 057 R15's "the last
    interactor sizes the tab").

    Not smallest-wins: a phone glancing at a tab would shrink the desktop
    that is working in it. Not first-wins either — the phone has to be
    able to take the grid over by typing. So the ladder below walks the
    interactions that take the tab and the ones that do not, and each
    rung of the one kind is next to a rung of the other.

    The watching attach is the interesting rung. It resizes nothing, so
    its snapshot is encoded at somebody else's geometry — which the
    reply has to say, or a `vt` client would replay 30 rows into the 20
    it built and wrap every one of them — and it is told whose.
    """
    started(env)

    desktop_cols, desktop_rows = 100, 30
    phone_cols, phone_rows = 60, 20
    resized_cols, resized_rows = 70, 22

    with env.client() as desktop, env.client() as phone:
        project = first_project(desktop)
        tab = quiet_tab(desktop, project, env.launch_cwd)

        def geometry() -> tuple[int, int]:
            dumped = desktop.dump(tab)
            return dumped["cols"], dumped["rows"]

        def settles_at(cols: int, rows: int) -> None:
            sessionlib.wait_until(
                lambda: geometry() == (cols, rows), 30.0, f"tab {tab} to reach {cols}x{rows}"
            )

        # 1. An explicit switch takes the tab. The resize is awaited
        # before the accepted line, so this is an assertion, not a wait.
        big, big_reply = attached_as(
            env,
            desktop,
            tab,
            dataplane.GHOSTTY_SNAPSHOT,
            cols=desktop_cols,
            rows=desktop_rows,
            take=True,
        )
        assert geometry() == (desktop_cols, desktop_rows)
        assert (big_reply.snapshot_cols, big_reply.snapshot_rows) == (
            desktop_cols,
            desktop_rows,
        ), (
            "the reply names the geometry the payload was encoded at, taking or "
            "not — here the one this attach asked for"
        )
        assert big_reply.owner["client_id"] == big.client_id, big_reply
        big.read_until_ready()

        # 2. A watching one takes nothing — and is told what it got and
        # whose size it is.
        small, small_reply = attached_as(
            env,
            phone,
            tab,
            dataplane.VT,
            cols=phone_cols,
            rows=phone_rows,
            take=False,
        )
        assert geometry() == (desktop_cols, desktop_rows)
        assert (small_reply.snapshot_cols, small_reply.snapshot_rows) == (
            desktop_cols,
            desktop_rows,
        )
        assert small_reply.owner["client_id"] == big.client_id, small_reply

        # And the payload really is that size: the composition pads to
        # the server's row count, so counting rows says which terminal
        # it was encoded for. Same cross-check the row-for-every-row
        # case below runs, asked of a geometry the client did not name.
        small.read_until_finish()
        dumped = desktop.dump(tab)
        assert dumped["rows"] == desktop_rows, dumped
        assert len(small.snap.plain_rows()) == dumped["scrollback_rows"] + dumped["rows"], (
            f"the payload carried {len(small.snap.plain_rows())} rows for a "
            f"{dumped['cols']}x{dumped['rows']} terminal; the phone asked for "
            f"{phone_cols}x{phone_rows}"
        )

        def delivered(marker: bytes) -> None:
            """Wait until the session has handed `marker` to the child —
            past the tab task, so whatever came before it on this
            connection has been decided too."""
            seen = bytearray()

            def arrived() -> bool:
                seen.extend(desktop.tab_capture_pty_input(tab))
                return marker in seen

            sessionlib.wait_until(arrived, 30.0, f"{marker!r} to reach the child")

        # 3. A byte that asks for nothing takes nothing; a key does.
        small.send_input(b"UNFLAGGED", take=dataplane.TAKE_NONE)
        delivered(b"UNFLAGGED")
        assert geometry() == (desktop_cols, desktop_rows), "an unflagged byte took the tab"
        small.send_input(b"\n", take=dataplane.TAKE_BEFORE)
        settles_at(phone_cols, phone_rows)

        # 4. Including when it takes the grid back.
        big.send_input(b"\n", take=dataplane.TAKE_BEFORE)
        settles_at(desktop_cols, desktop_rows)

        # 5. A resize takes it only when its window has focus.
        small.send_resize(resized_cols, resized_rows, focused=False)
        small.send_input(b"AFTER_UNFOCUSED", take=dataplane.TAKE_NONE)
        delivered(b"AFTER_UNFOCUSED")
        assert geometry() == (desktop_cols, desktop_rows), "an unfocused resize took the tab"
        small.send_resize(resized_cols, resized_rows, focused=True)
        settles_at(resized_cols, resized_rows)

        # 6. Reading is not. Neither a dump nor a subscription states a
        # geometry, and a client that only looks must leave the grid
        # where the owner put it.
        with env.client() as bystander:
            dumped = bystander.dump(tab)
            assert (dumped["cols"], dumped["rows"]) == (resized_cols, resized_rows)
            with EventStream(env.socket) as observer:
                observer.subscribe()
                assert geometry() == (resized_cols, resized_rows)

        big.close()
        small.close()

    env.stop_over_the_wire()


# ---------------------------------------------------------------------------
# 2. Handshake rejections are a JSON line and a close — never binary
# ---------------------------------------------------------------------------


def test_a_refused_handshake_is_one_json_line_and_a_close(env):
    """A tab that is not a tab, a wrong protocol, a wrong session.

    The shared assertion is [`DataPlane.trailing`]: a refusal writes one
    line and closes, so a client that mis-parses the error can never go
    on to read a preamble that is not there. `trailing` is captured by
    the handshake helper itself, which is why every case below can state
    it in one line.
    """
    started(env)

    with env.client() as client:
        project = first_project(client)
        tab = quiet_tab(client, project, env.launch_cwd)
        who = client.call("session.identify")

        # `attach` names a tab. It carried a bearer token until this
        # generation, so a hex string is worth stating: it is a
        # malformed id and not a credential this session goes looking
        # for.
        with DataPlane(env.socket) as bogus:
            reply = bogus.send_handshake(
                {
                    "attach": "f" * 32,
                    "protocol_version": dataplane.SESSION_PROTOCOL_VERSION,
                    "session_id": who["session_id"],
                    "kinds": [dataplane.GHOSTTY_SNAPSHOT],
                    "cols": COLS,
                    "rows": ROWS,
                    "libghostty_build": who["libghostty_build"],
                    "take": True,
                    "client_id": "roosttest",
                }
            )
            assert reply.ok is False, reply
            assert reply.code == "invalid-param", reply
            assert bogus.trailing == b"", bogus.trailing

        # Checked BEFORE everything else: two ends that disagree about
        # the protocol disagree about what every other term means.
        conn, reply = dial(env, client, tab, protocol_version=1)
        with conn:
            assert reply.ok is False, reply
            assert reply.code == "protocol-mismatch", reply
            assert conn.trailing == b"", conn.trailing

        # The session binding: a dial prepared for one session must not
        # be served by another listening at the same path.
        conn, reply = dial(env, client, tab, session_id="01KSOMEBODYELSE0000000000")
        with conn:
            assert reply.ok is False, reply
            assert reply.code == "session-mismatch", reply
            assert conn.trailing == b"", conn.trailing

    env.stop_over_the_wire()


def test_a_handshake_attaches_and_resumes_on_one_connection(env):
    """The whole of an attach: one connection states the tab and the
    terms.

    The whole round trip through a real daemon — negotiate, read the
    payload, drop, come back with the identity the accepted reply
    stated — because the handshake is the only thing standing between a
    client and a tab.
    """
    started(env)

    with env.client() as client:
        project = first_project(client)
        tab = quiet_tab(client, project, env.launch_cwd)
        who = client.call("session.identify")

        with DataPlane(env.socket) as conn:
            reply = conn.attach(
                tab,
                who["session_id"],
                who["libghostty_build"],
                cols=COLS,
                rows=ROWS,
                take=True,
            )
            assert reply.ok, (reply.code, reply.message)
            assert reply.mode == "snapshot", reply
            assert (reply.snapshot_cols, reply.snapshot_rows) == (COLS, ROWS), reply
            conn.read_until_finish()
            fence = conn.last_seq or reply.seq
            identity = (reply.server_epoch, reply.tab_generation)

        with DataPlane(env.socket) as again:
            resumed = again.attach(
                tab,
                who["session_id"],
                who["libghostty_build"],
                cols=COLS,
                rows=ROWS,
                take=False,
                resume_from_seq=fence + 1,
                server_epoch=identity[0],
                tab_generation=identity[1],
            )
            assert resumed.ok, (resumed.code, resumed.message)
            assert resumed.mode == "resume", resumed
            assert resumed.seq == fence, resumed

        # The generation check runs on the raw line, ahead of the typed
        # decode, so it wins over terms that would not decode at all.
        with DataPlane(env.socket) as ancient:
            reply = ancient.send_handshake(
                {
                    "attach": str(tab),
                    "protocol_version": 1,
                    "kinds": [dataplane.GHOSTTY_SNAPSHOT],
                    "cols": "eighty",
                }
            )
            assert reply.ok is False, reply
            assert reply.code == "protocol-mismatch", reply
            assert ancient.trailing == b"", ancient.trailing

        # And a term left out is named rather than reported as "bad
        # JSON".
        with DataPlane(env.socket) as partial:
            reply = partial.send_handshake(
                {
                    "attach": str(tab),
                    "protocol_version": dataplane.SESSION_PROTOCOL_VERSION,
                    "kinds": [dataplane.GHOSTTY_SNAPSHOT],
                    "cols": COLS,
                    "rows": ROWS,
                    "libghostty_build": who["libghostty_build"],
                    "take": True,
                    "client_id": "roosttest",
                }
            )
            assert reply.ok is False, reply
            assert reply.code == "parse-error", reply
            assert "session_id" in reply.message, reply.message

    env.stop_over_the_wire()


def test_a_handshake_refuses_what_it_cannot_serve(env):
    """The validation matrix, on the one connection that runs it.

    Each code instructs differently — `unsupported-kind` and
    `build-mismatch` both mean "we cannot talk", `not-found` means "that
    tab is gone" — so each is asserted by code, not merely as a failure.
    """
    started(env)

    with env.client() as client:
        project = first_project(client)
        tab = quiet_tab(client, project, env.launch_cwd)
        build = client.call("session.identify")["libghostty_build"]

        unknown = negotiated(env, client, tab, kinds=["hologram", "sixel-mosaic"])
        assert unknown.code == "unsupported-kind", unknown

        # A list that MIXES an unknown kind with a servable one is fine:
        # the client states a preference order and the first servable
        # entry wins.
        mixed = negotiated(
            env, client, tab, kinds=["sixel-mosaic", dataplane.GHOSTTY_SNAPSHOT]
        )
        assert mixed.kind == dataplane.GHOSTTY_SNAPSHOT, mixed

        # `ghostty-snapshot` alone: the one kind whose eligibility
        # depends on the build, so a skew has nothing left to fall back
        # to. (Offer `vt` beside it and it does — the case below.)
        mismatch = negotiated(
            env, client, tab, kinds=[dataplane.GHOSTTY_SNAPSHOT],
            libghostty_build=SKEWED_BUILD,
        )
        assert mismatch.code == "build-mismatch", mismatch
        # Both strings are named so a client can tell which side to move.
        assert build in mismatch.message
        assert SKEWED_BUILD in mismatch.message

        zero = negotiated(env, client, tab, cols=0, rows=ROWS)
        assert zero.code == "invalid-param", zero

        client.close_tab(tab)
        sessionlib.wait_until(
            lambda: tab not in tab_ids(client), 20.0, f"tab {tab} to close"
        )
        gone = negotiated(env, client, tab)
        assert gone.code == "not-found", gone

    env.stop_over_the_wire()


# ---------------------------------------------------------------------------
# 2b. Negotiation: servable, then eligible, in the client's order
# ---------------------------------------------------------------------------


def test_a_matching_client_still_gets_ghostsnp_and_can_ask_for_vt(env):
    """The two kinds, and what picks between them (plan 053 §3.2).

    A kind is *servable* when the session advertises it and *eligible*
    when its own requirement holds — an exact `libghostty_build` for
    `ghostty-snapshot`, nothing at all for `vt`. The client's list is a
    preference order over that, which is why the same session hands the
    same tab a different kind depending only on what was asked for.
    """
    started(env)

    with env.client() as client:
        identity = client.call("session.identify")
        assert identity["payload_kinds"] == [dataplane.GHOSTTY_SNAPSHOT, dataplane.VT], (
            identity["payload_kinds"]
        )
        project = first_project(client)
        tab = quiet_tab(client, project, env.launch_cwd)

        # Fidelity first: an unskewed client is served the snapshot,
        # which `vt` never displaces.
        both = negotiated(
            env, client, tab, kinds=[dataplane.GHOSTTY_SNAPSHOT, dataplane.VT]
        )
        assert both.kind == dataplane.GHOSTTY_SNAPSHOT, both

        # And a client that asks for `vt` alone gets it whatever its
        # build says — the kind has no build requirement, so the string
        # is not consulted at all.
        assert negotiated(env, client, tab, kinds=[dataplane.VT]).kind == dataplane.VT
        skewed = negotiated(
            env, client, tab, kinds=[dataplane.VT], libghostty_build=SKEWED_BUILD
        )
        assert skewed.kind == dataplane.VT, skewed

    env.stop_over_the_wire()


def test_a_build_skew_lands_on_vt_unless_the_client_offers_nothing_else(env):
    """The upgrade trap, from the server's side.

    A session whose libghostty pin does not match the client's is the
    common case R3 exists for — a package upgrade under a running
    daemon. Offering `vt` is what turns it from a refusal into a
    connection; a client that offers only `ghostty-snapshot` is still
    refused, and told which of the two strings to move.

    The session is the one wearing the fake build here, which is the
    real shape: the client knows its own pin and cannot know it is the
    one that moved.
    """
    started(env, ROOST_SESSION_FAKE_BUILD=SKEWED_BUILD)

    with env.client() as client:
        assert client.call("session.identify")["libghostty_build"] == SKEWED_BUILD
        project = first_project(client)
        tab = quiet_tab(client, project, env.launch_cwd)
        # This client's own pin, which the session no longer matches.
        mine = "ghostty-1111111111111111+real.plan053"

        fallback = negotiated(
            env,
            client,
            tab,
            kinds=[dataplane.GHOSTTY_SNAPSHOT, dataplane.VT],
            libghostty_build=mine,
        )
        assert fallback.kind == dataplane.VT, fallback

        refused = negotiated(
            env,
            client,
            tab,
            kinds=[dataplane.GHOSTTY_SNAPSHOT],
            libghostty_build=mine,
        )
        assert refused.code == "build-mismatch", refused

        # Servable-but-ineligible and not-servable-at-all stay different
        # answers: one says "we cannot agree on a format", the other
        # "I have never heard of that one".
        unknown = negotiated(
            env, client, tab, kinds=["sixel-mosaic"], libghostty_build=mine
        )
        assert unknown.code == "unsupported-kind", unknown

    env.stop_over_the_wire()


def test_the_legacy_kinds_knob_restores_the_pre_vt_session(env):
    """The shape a client that predates `vt` has to keep working against.

    `ROOST_SESSION_LEGACY_KINDS` exists for exactly one reason: with
    `vt` served, a build skew connects, and the client's "this session
    needs a restart" flow loses its only end-to-end route. This is the
    session half of that fixture — the daemon advertises what it did
    before R3, and a skew is refused again.
    """
    started(env, ROOST_SESSION_LEGACY_KINDS="1")

    with env.client() as client:
        identity = client.call("session.identify")
        assert identity["payload_kinds"] == [dataplane.GHOSTTY_SNAPSHOT], (
            identity["payload_kinds"]
        )

        project = first_project(client)
        tab = quiet_tab(client, project, env.launch_cwd)

        # Not advertised is not servable: `vt` is refused as a kind this
        # session has never heard of, not as one it declined to serve.
        unknown = negotiated(env, client, tab, kinds=[dataplane.VT])
        assert unknown.code == "unsupported-kind", unknown

        assert (
            negotiated(
                env, client, tab, kinds=[dataplane.GHOSTTY_SNAPSHOT, dataplane.VT]
            ).kind
            == dataplane.GHOSTTY_SNAPSHOT
        )

        # And the refusal the UI's restart prompt is raised from.
        mismatch = negotiated(
            env,
            client,
            tab,
            kinds=[dataplane.GHOSTTY_SNAPSHOT, dataplane.VT],
            libghostty_build=SKEWED_BUILD,
        )
        assert mismatch.code == "build-mismatch", mismatch

    env.stop_over_the_wire()


# ---------------------------------------------------------------------------
# 3. The fence and the ordering it buys
# ---------------------------------------------------------------------------


def test_ready_leads_the_snapshot_and_the_seqs_are_contiguous(env):
    """READY first, then history, then live frames from the fence.

    READY is where a client can first render, so the server sends
    everything through it at full speed before it starts interleaving —
    a history page ahead of it would be catch-up the client cannot place
    yet. The tab is parked on `sleep`, so "no PTY frame before READY" is
    a real observation rather than a lucky one.

    Contiguity is not asserted here because `DataPlane` asserts it at
    every frame: the fence `S` from the reply means the next PTY frame is
    `S+1` and each one after it is exactly one more.
    """
    started(env)

    with env.client() as client:
        project = first_project(client)
        tab = quiet_tab(client, project, env.launch_cwd)
        seed(client, tab, seed_bytes(400))
        wait_dump_contains(client, tab, "seed-0399")

        conn, reply = attached(env, client, tab)
        assert reply.mode == "snapshot", reply
        conn.read_until_finish()

        # 400 lines into a 24-row viewport, so the scrollback behind
        # READY is real and its absence would be a regression rather
        # than a property of the tab.
        conn.snap.assert_ready_leads(expect_history=True)
        assert conn.snap.finish_seen
        assert conn.first_pty_at_frame is None, (
            "a quiesced tab produced PTY frames during its own snapshot"
        )

        # Past the fence: live bytes carry `S+1`, and `DataPlane` fails
        # the read itself if they do not.
        client.tab_feed_pty_bytes(tab, b"POST-FENCE-MARKER\r\n")
        frames = conn.read_frames_until(
            lambda f: b"POST-FENCE-MARKER" in pty_payload([f]),
            timeout=20.0,
            what="the post-fence marker",
        )
        live = [f for f in frames if f.frame_type == dataplane.FRAME_PTY]
        assert live[0].pty()[0] == reply.seq + 1, (live[0].pty()[0], reply.seq)
        conn.close()

    env.stop_over_the_wire()


def test_finish_arrives_under_a_flooding_producer(env):
    """A `yes`-style child cannot starve the snapshot.

    Live PTY traffic leads by design — a keystroke's echo must not queue
    behind a scrollback page — so without a floor an endless producer
    would defer FINISH forever. The floor is `PTY_BURST_BYTES` of payload
    or `SNAP_PROGRESS_INTERVAL`, whichever comes first, and this is what
    it buys.

    "Leads" begins at READY, not before it. Against a tab producing at
    memory speed this is the case where that distinction is visible: the
    pump absorbs tee records while the prefix is still going out and
    holds them (§4.3 step 3), so the first frames on the wire are the
    snapshot's, and the flood only starts appearing behind READY. Before
    that hold existed this tab put 40-plus PTY frames on the wire ahead
    of the first SNAP frame — frames a client had no terminal to apply
    yet — which is exactly what the ordering assertion below would have
    caught.
    """
    started(env)

    with env.client() as client:
        project = first_project(client)
        tab = flooding_tab(client, project, env.launch_cwd)
        # The producer is running before the attach, so the snapshot is
        # taken against a tab that is already spewing.
        wait_dump_contains(client, tab, "spam")

        conn, reply = attached(env, client, tab)
        assert reply.mode == "snapshot", reply
        conn.read_frames_until(
            lambda f: conn.snap.finish_seen or f.frame_type == dataplane.FRAME_ERROR,
            timeout=30.0,
            what="FINISH under sustained output",
        )
        assert conn.error is None, conn.error
        assert conn.snap.finish_seen
        # The producer's frames may all land BEHIND FINISH on a slow
        # machine: the snapshot is small and the pump drains it in a few
        # passes, so whether any PTY frame beats FINISH onto the wire is
        # a race this case must not bet on (it did once, on a shared CI
        # runner). The producer is endless, so reading on until the
        # first PTY frame is deterministic — and proves live output
        # keeps flowing after the snapshot completes, which is the half
        # of the claim FINISH itself doesn't cover.
        if conn.pty_bytes == 0:
            conn.read_frames_until(
                lambda f: f.frame_type == dataplane.FRAME_PTY,
                timeout=30.0,
                what="live output after FINISH",
            )
        assert conn.pty_bytes > 0, "the producer wrote nothing during the attach"
        # The flood reached the wire only behind READY. `DataPlane` fails
        # the read itself on a PTY frame ahead of the prefix; this states
        # the ordering directly, on the one tab busy enough for it to be
        # a real observation rather than a vacuous one.
        assert conn.ready_at_frame is not None
        assert conn.first_pty_at_frame is not None
        assert conn.first_pty_at_frame > conn.ready_at_frame, (
            conn.first_pty_at_frame,
            conn.ready_at_frame,
        )
        # And the prefix was one frame: the server cuts its first SNAP
        # frame exactly on the READY boundary, which is what keeps the
        # boundary observable on the wire instead of buried mid-frame.
        assert conn.snap_frames_at_ready == 1, conn.snap_frames_at_ready
        conn.close()

        # Bounded on purpose: the loop burns a core, so it goes away as
        # soon as the case has its answer.
        client.close_tab(tab)

    env.stop_over_the_wire()


# ---------------------------------------------------------------------------
# 3b. `vt`: one empty SNAP closes the payload, and nothing overtakes it
# ---------------------------------------------------------------------------


def wide_tab_seeded(client: Roost, project: int, cwd, argv: list[str]) -> int:
    """A [`WIDE_COLS`]-wide tab filled to the retention limit.

    The size is the point: the payload it produces outgrows the socket's
    send buffer, so a forwarder that has not been read from is provably
    still inside it.
    """
    tab = sized_tab(client, project, cwd, WIDE_COLS, argv)
    seed(client, tab, wide_seed_bytes(WIDE_LINES), chunk=128 * 1024)
    wait_dump_contains(client, tab, "WIDE_FENCE", timeout=120.0)
    return tab


def test_a_vt_payload_always_ends_in_one_empty_snap(env):
    """The marker, on the two shapes that could lose it.

    A VT byte stream says nothing about its own end — that is the whole
    difference from GHOSTSNP, whose FINISH record is inside the format —
    so the empty `SNAP` frame is the only thing telling a client its
    terminal is complete. It rides the same write as the payload's last
    frame, never a later pass, because a later pass flushes held PTY
    first.

    The first tab makes that ordering a real observation rather than a
    lucky one: nothing is read until a live byte is *proved* to be
    sitting on the server, so the forwarder is holding a tee record
    while it is still mid-payload. The second is the smallest payload
    there is, and pins the marker as unconditional — a terminator
    emitted only where the content made it worth one would pass every
    other case.
    """
    started(env)

    with env.client() as client:
        project = first_project(client)
        flooded = wide_tab_seeded(
            client, project, env.launch_cwd, ["/bin/sh", "-c", "exec sleep 300"]
        )

        conn, reply = attached_as(
            env, client, flooded, dataplane.VT, cols=WIDE_COLS
        )
        assert reply.mode == "snapshot", reply
        # Seeded and confirmed landed before a single frame is read.
        client.tab_feed_pty_bytes(flooded, b"VT_AFTER_TERMINATOR\r\n")
        wait_dump_contains(client, flooded, "VT_AFTER_TERMINATOR")

        conn.read_until_finish(timeout=90.0)
        assert conn.snap.terminator_frames == 1, conn.snap.terminator_frames
        # Not merely "more than one": `vt` holds every PTY frame behind
        # its whole payload and drains the tee only between writes, so
        # the frame size is what bounds how long a tab goes unread. At
        # the wire's own 1 MiB cap this megabyte-and-change fixture
        # would be two frames, one drain apart.
        payload_frames = conn.snap_frames - conn.snap.terminator_frames
        assert payload_frames >= 8, (payload_frames, conn.snap.total_bytes)
        # `DataPlane` fails the read itself on a PTY frame ahead of the
        # terminator; this states the ordering directly, on the one tab
        # that had live output waiting the whole time.
        assert conn.first_pty_at_frame is None, conn.first_pty_at_frame

        # And the record it was holding arrives behind the marker.
        conn.read_frames_until(
            lambda f: b"VT_AFTER_TERMINATOR" in pty_payload([f]),
            timeout=30.0,
            what="the live byte held through the payload",
        )
        assert conn.first_pty_at_frame > conn.ready_at_frame, (
            conn.first_pty_at_frame,
            conn.ready_at_frame,
        )
        conn.close()
        client.close_tab(flooded)

        fresh = quiet_tab(client, project, env.launch_cwd)
        conn, _reply = attached_as(env, client, fresh, dataplane.VT)
        conn.read_until_finish()
        assert conn.snap.terminator_frames == 1, conn.snap.terminator_frames
        assert conn.snap_frames == 2, (
            f"a fresh tab's whole composition fits one frame plus the marker, "
            f"got {conn.snap_frames} SNAP frames"
        )
        # A composition with no content at all is still the mode sweeps,
        # the pad and a cursor address.
        assert conn.snap.total_bytes > 0
        conn.close()

    env.stop_over_the_wire()


def test_a_child_dying_inside_a_vt_payload_still_gets_exit_last(env):
    """EXIT is the connection's last frame, terminator or not.

    The child ends itself rather than being closed, because the wait
    below needs something the exit is what causes: `tab.close` removes
    the workspace row on the way in, so it would leave nothing to watch
    and "the tab died mid-payload" would be a hope. A child parked on
    `read` publishes its own exit, and that publish is what closes the
    row — so the row going away is the control socket's proof the exit
    is on the tee, with the forwarder still inside the payload.
    """
    started(env)

    with env.client() as client:
        project = first_project(client)
        dying = wide_tab_seeded(
            client, project, env.launch_cwd, ["/bin/sh", "-c", "read _"]
        )

        conn, _reply = attached_as(
            env, client, dying, dataplane.VT, cols=WIDE_COLS
        )
        client.send(dying, b"\n")
        sessionlib.wait_until(
            lambda: dying not in tab_ids(client),
            30.0,
            f"tab {dying}'s row to close at its child's exit",
        )

        conn.read_until_finish(timeout=90.0)
        assert conn.snap.terminator_frames == 1, conn.snap.terminator_frames
        assert conn.first_pty_at_frame is None, conn.first_pty_at_frame

        ending = conn.drain_to_close(timeout=60.0)
        assert ending.kind == "exit", ending
        conn.close()

    env.stop_over_the_wire()


def test_the_vt_payload_carries_a_row_for_every_row_the_dump_reports(env):
    """The payload and `tab.dump` describe the same screen.

    Frame accounting and row cross-checking, not a decode: the escapes
    are skipped rather than applied (see `dataplane.VtPayload`), and
    what is compared is how many rows the payload carried and where the
    seeded lines sit among them. The composition pads to the terminal's
    total row count precisely so a client's viewport lines up, which is
    what makes the count exact rather than approximate — and `tab.dump`
    asking for everything is the same terminal counted the other way.

    Replay fidelity is proved where a real parser can do it:
    `crates/roost-vt/tests/vt_dump_test.rs` and
    `attach_stream_test::vt_fidelity_at_the_fence`.
    """
    started(env)

    with env.client() as client:
        project = first_project(client)
        tab = quiet_tab(client, project, env.launch_cwd)
        seed(client, tab, seed_bytes(400))
        wait_dump_contains(client, tab, "seed-0399")

        conn, _reply = attached_as(env, client, tab, dataplane.VT)
        conn.read_until_finish()
        conn.close()

        dumped = client.dump(tab, scrollback=MAX_DUMP_SCROLLBACK)
        assert len(dumped["scrollback_text"]) == dumped["scrollback_rows"], dumped
        assert len(dumped["rows_text"]) == dumped["rows"], dumped

        rows = conn.snap.plain_rows()
        assert len(rows) == dumped["scrollback_rows"] + dumped["rows"], (
            f"the payload carried {len(rows)} rows; the dump reports "
            f"{dumped['scrollback_rows']} of history above {dumped['rows']} viewport rows"
        )

        # Position for position, over every row that carries anything —
        # a payload that lost or duplicated a blank row would still have
        # the right total and the wrong offsets.
        served = dumped["scrollback_text"] + dumped["rows_text"]
        mismatched = [
            (index, rows[index], text)
            for index, text in enumerate(served)
            if text and rows[index].rstrip() != text
        ]
        assert not mismatched, mismatched[:3]
        assert sum(1 for text in served if text.startswith("seed-")) == 400, served[:3]

    env.stop_over_the_wire()


# ---------------------------------------------------------------------------
# 4. Resume
# ---------------------------------------------------------------------------


def test_resume_replays_the_ring_with_no_snapshot(env):
    """The optimization, honored: the client asks for what it missed.

    A resume that is accepted sends no SNAP frames at all — the whole
    point is that the client already has the terminal and needs only the
    bytes it was away for. `mode` is how the server says which it chose,
    and a client never has to handle a resume *failure*.
    """
    started(env)

    with env.client() as client:
        project = first_project(client)
        tab = quiet_tab(client, project, env.launch_cwd)
        seed(client, tab, seed_bytes(100))
        wait_dump_contains(client, tab, "seed-0099")

        first, identity = attached(env, client, tab)
        first.read_until_finish()
        resume_from = first.next_seq
        first.close()

        # Produced while nobody was attached — exactly what the ring is
        # for.
        client.tab_feed_pty_bytes(tab, b"MISSED-WHILE-AWAY\r\n")
        wait_dump_contains(client, tab, "MISSED-WHILE-AWAY")

        conn, resumed = dial(
            env,
            client,
            tab,
            resume_from_seq=resume_from,
            server_epoch=identity.server_epoch,
            tab_generation=identity.tab_generation,
        )
        assert resumed.ok, (resumed.code, resumed.message)
        assert resumed.mode == "resume", resumed
        assert resumed.seq == resume_from - 1, (resumed.seq, resume_from)

        frames = conn.read_frames_until(
            lambda f: b"MISSED-WHILE-AWAY" in pty_payload([f]),
            timeout=20.0,
            what="the bytes the client missed",
        )
        assert frames[0].pty()[0] == resume_from, (frames[0].pty()[0], resume_from)

        # "No snapshot" is a claim about the WHOLE connection, not about
        # the prefix that happened to reach the marker — a server that
        # started interleaving SNAP frames afterwards would satisfy a
        # mid-stream check and still be wrong. So the tab is ended and
        # the stream drained to its terminal frame before the count is
        # read.
        client.close_tab(tab)
        ending = conn.drain_to_close(timeout=30.0)
        assert ending.kind in {"exit", "eof"}, ending
        assert conn.snap_frames == 0, (
            f"a resume carried {conn.snap_frames} SNAP frames across its whole stream"
        )
        conn.close()

    env.stop_over_the_wire()


def test_a_restarted_daemon_never_resumes_a_stale_stream(env):
    """The restart case (plan 036 AC-4), made deterministic.

    A per-tab counter alone would collide across a restart — a fresh
    process would hand out generation 1 for a different pipeline and
    silently accept a stream from the old one. The `server_epoch` is
    random per process, so an old identity cannot match a new one and the
    server falls back to a full snapshot **in the same reply**, never an
    error.

    The trap this case has to avoid is proving nothing: a snapshot
    fallback is *also* what a seq the ring no longer covers produces, so
    a bare "stale identity → snapshot" assertion passes just as happily
    against a coincidental ring miss. So the same seq is resumed twice on
    the restarted daemon — once with the CORRECT identity, which must
    come back `resume` and thereby proves the ring covers it, and then
    with the stale one, which must come back `snapshot`. Identity is the
    only variable between the two answers.
    """
    started(env)

    with env.client() as client:
        project = first_project(client)
        tab = quiet_tab(client, project, env.launch_cwd)
        seed(client, tab, seed_bytes(50))
        wait_dump_contains(client, tab, "seed-0049")

        conn, old_identity = attached(env, client, tab)
        conn.read_until_finish()
        conn.close()

    env.stop_over_the_wire()
    env.wait_socket_gone()
    started(env)

    with env.client() as client:
        # The layout rehydrates as fresh shells, so the ids are new: the
        # tab is found by the cwd it was restored into.
        restored = [t for t in client.tabs() if t["cwd"] == str(env.launch_cwd)]
        assert restored, client.tabs()
        tab = int(restored[0]["id"])

        first, fresh_identity = attached(env, client, tab)
        first.read_until_finish()
        assert fresh_identity.server_epoch != old_identity.server_epoch, (
            "a restarted session reused its predecessor's epoch"
        )
        # The attach resized the restored tab, and the session refuses a
        # resume from before output written after a grid change (plan 072
        # D4b) — so the point both dials below ask for has to be past a
        # record written after it, or the honest one would come back
        # `snapshot` too.
        client.tab_feed_pty_bytes(tab, b"PAST-THE-RESIZE\r\n")
        first.read_frames_until(
            lambda f: b"PAST-THE-RESIZE" in pty_payload([f]),
            timeout=20.0,
            what="a record written after the attach's resize",
        )
        first.close()

        # Ring content behind the seq both handshakes below will ask for.
        client.tab_feed_pty_bytes(tab, b"AFTER-RESTART\r\n")
        wait_dump_contains(client, tab, "AFTER-RESTART")
        resume_from = first.next_seq

        # Control: the correct identity resumes, which is what makes
        # `resume_from` demonstrably ring-covered. A resume does not
        # consume the ring, so the same seq is still covered below.
        honest, honest_reply = dial(
            env,
            client,
            tab,
            resume_from_seq=resume_from,
            server_epoch=fresh_identity.server_epoch,
            tab_generation=fresh_identity.tab_generation,
        )
        assert honest_reply.ok, (honest_reply.code, honest_reply.message)
        assert honest_reply.mode == "resume", honest_reply
        honest.close()

        # The case: same tab, same seq, same ring — only the identity is
        # the dead process's, and that alone forces the full snapshot.
        stale, stale_reply = dial(
            env,
            client,
            tab,
            resume_from_seq=resume_from,
            server_epoch=old_identity.server_epoch,
            tab_generation=old_identity.tab_generation,
        )
        assert stale_reply.ok, (stale_reply.code, stale_reply.message)
        assert stale_reply.mode == "snapshot", stale_reply
        stale.read_until_ready()
        assert stale.snap_frames > 0
        stale.close()

    env.stop_over_the_wire()


# ---------------------------------------------------------------------------
# 5. Lifecycle: exit, disconnect, stop, and a killed daemon
# ---------------------------------------------------------------------------


def test_exit_is_the_final_frame_on_a_natural_child_exit(env):
    """EXIT closes the connection and nothing follows it.

    The child is held on a `read` so the attach is established *before*
    the exit — the input that releases it goes down the data plane as an
    `INPUT` frame, which is also what proves the client → server
    direction is wired at all.
    """
    started(env)

    with env.client() as client:
        project = first_project(client)
        tab = open_tab(
            client,
            project,
            env.launch_cwd,
            ["/bin/sh", "-c", "read line; echo done; exit 0"],
        )

        conn, _reply = attached(env, client, tab)
        conn.read_until_finish()

        conn.send_input(b"go\n", take=dataplane.TAKE_BEFORE)
        ending = conn.drain_to_close(timeout=30.0)
        assert ending.kind == "exit", ending
        assert ending.exit_code == 0, ending
        assert b"done" in pty_payload(ending.frames)
        # `final_seq` is one past the last PTY record, which is what lets
        # a client tell "I have everything" from "I am missing the tail".
        assert ending.final_seq == conn.last_seq + 1, (ending.final_seq, conn.last_seq)
        conn.close()

        sessionlib.wait_until(
            lambda: tab not in tab_ids(client), 20.0, f"tab {tab} to close on its own"
        )

    env.stop_over_the_wire()


def test_a_disconnect_leaves_the_tab_running_but_a_stop_labels_it(env):
    """Detaching is not stopping.

    A data connection is a *view*: dropping it must leave the tab and its
    child exactly where they were, which is the whole premise of a host
    session outliving its client. A `session.stop`, by contrast, is the
    end of the tab — and it says so, with the matching ERROR code, rather
    than dropping the socket and leaving the client to guess.
    """
    started(env)

    with env.client() as client:
        project = first_project(client)
        tab = quiet_tab(client, project, env.launch_cwd)

        conn, _reply = attached(env, client, tab)
        conn.read_until_ready()
        conn.close()

        assert tab in tab_ids(client), "closing a data connection closed the tab"
        assert client.dump_text(tab) is not None

        # And the tab is still attachable, so nothing about the detach
        # left the pipeline in a half state.
        conn, _reply = attached(env, client, tab)
        conn.read_until_ready()

        # Mid-attach, from another connection: the stop runs while this
        # data connection is live and reading.
        stopped: list[dict] = []
        stopper = threading.Thread(target=lambda: stopped.append(env.stop_over_the_wire()))
        stopper.start()
        try:
            ending = conn.drain_to_close(timeout=60.0)
        finally:
            stopper.join(timeout=scaled_timeout(90.0))
        assert not stopper.is_alive(), "session.stop never returned"
        assert stopped, "the stop produced no reap report"
        assert ending.kind == "error", ending
        assert ending.code == "shutting-down", ending
        conn.close()

    env.wait_socket_gone()


def test_a_sigkilled_daemon_drops_the_attach_and_a_restart_recovers(env):
    """No finalizer runs, so EOF is the only signal — and it is enough.

    The labeled ERROR is best-effort by contract; a killed process cannot
    write one, and a client that treated a bare close as a protocol
    violation would be unable to survive the one failure mode it is
    guaranteed to meet.
    """
    launch = started(env)

    with env.client() as client:
        project = first_project(client)
        tab = quiet_tab(client, project, env.launch_cwd)
        conn, _reply = attached(env, client, tab)
        conn.read_until_ready()

    os.kill(launch.verdict.pid, signal.SIGKILL)
    env.wait_pid_gone(launch.verdict.pid)

    ending = conn.drain_to_close(timeout=30.0)
    assert ending.kind == "eof", ending
    conn.close()

    started(env)
    assert env.identify()["session_id"]
    env.stop_over_the_wire()


# ---------------------------------------------------------------------------
# 6. The server terminal is authoritative with nobody attached
# ---------------------------------------------------------------------------

CPR_PATTERN = re.compile(rb"\x1b\[\d+;\d+R")


def test_a_terminal_query_is_answered_exactly_once_with_no_client(env):
    """A child asks where the cursor is; the *server* answers.

    This is the deviation the architecture left open in HS-1a: the tab's
    terminal is real and running whether or not anyone is looking at it,
    so a device query gets an answer with no client attached at all — and
    exactly one answer, because there is exactly one terminal that may
    speak for the tab.

    The cursor is parked at a fixed cell first so the reply has a known
    length and a known body; `dd` (rather than `cat`) is the reader
    because it writes its 6 bytes and exits, which flushes the file
    instead of leaving them in a block buffer.
    """
    started(env)

    answer = env.root / "cpr.bin"
    script = (
        "stty raw -echo; "
        "printf '\\033[9;9H\\033[6n'; "
        f"dd bs=1 count=6 of='{answer}' 2>/dev/null; "
        "exec sleep 300"
    )

    with env.client() as client:
        project = first_project(client)
        tab = open_tab(client, project, env.launch_cwd, ["/bin/sh", "-c", script])

        sessionlib.wait_until(
            lambda: answer.is_file() and answer.stat().st_size == 6,
            30.0,
            "the child to receive its cursor-position report",
        )
        assert answer.read_bytes() == b"\x1b[9;9R", answer.read_bytes()

        # Exactly once, from the other side: everything the session has
        # queued toward the child carries one reply, not two.
        queued = client.tab_capture_pty_input(tab, drain=False)
        assert len(CPR_PATTERN.findall(queued)) == 1, queued

    env.stop_over_the_wire()


def test_dumps_are_served_headless_from_the_server_terminal(env):
    """`tab.dump` and `tab.dump_resolved` on a session socket.

    Both walk the same server terminal the data plane snapshots, which is
    what makes them usable as the oracle the Rust client compares its
    decode against. The resolved form is the interesting one: it runs the
    production color resolver, so an SGR that never reached a renderer
    still resolves to the colors a renderer would paint.
    """
    started(env)

    with env.client() as client:
        project = first_project(client)
        tab = quiet_tab(client, project, env.launch_cwd)
        client.tab_feed_pty_bytes(tab, b"PLAIN-MARKER\r\n\x1b[31mRED-MARKER\x1b[0m\r\n")
        wait_dump_contains(client, tab, "RED-MARKER")

        dump = client.dump(tab)
        assert (dump["cols"], dump["rows"]) == (COLS, ROWS), dump
        assert any("PLAIN-MARKER" in row for row in dump["rows_text"]), dump["rows_text"]

        resolved = client.tab_dump_resolved(tab)
        assert (resolved["cols"], resolved["rows"]) == (COLS, ROWS), resolved
        cells = {(c["row"], c["col"]): c for c in resolved["cells"]}
        plain_row = next(i for i, row in enumerate(dump["rows_text"]) if "PLAIN-MARKER" in row)
        red_row = next(i for i, row in enumerate(dump["rows_text"]) if "RED-MARKER" in row)
        plain = cells[(plain_row, 0)]
        red = cells[(red_row, 0)]
        assert plain["text"] == "P", plain
        assert red["text"] == "R", red
        assert red["fg"] != plain["fg"], (red, plain)

    env.stop_over_the_wire()


def test_tab_dump_serves_history_above_the_viewport(env):
    """`scrollback` on a session socket: contiguous, clamped, opt-in.

    The contract that makes the history usable is **adjacency** — the
    last entry is the row immediately above `rows_text[0]`, so a caller
    can concatenate the two and read a screen that scrolled past. A
    session terminal is never scrolled, so here the history is all of
    it; the scrolled anchor is the UI socket's case
    (`test_tab_dump_scrollback.py`) and the reader's unit tests.

    An oversized ask is clamped rather than refused: a client asking for
    "everything" should not have to know the cap to avoid an error.
    """
    started(env)

    with env.client() as client:
        project = first_project(client)
        tab = quiet_tab(client, project, env.launch_cwd)
        seed(client, tab, seed_bytes(400))
        wait_dump_contains(client, tab, "seed-0399")

        asked = client.dump(tab, scrollback=50)
        assert len(asked["scrollback_text"]) == 50, asked["scrollback_text"]
        assert asked["scrollback_rows"] > 50, asked["scrollback_rows"]
        # The join is the whole point: history's tail and the viewport's
        # head are consecutive lines of one seeded run.
        above = asked["scrollback_text"][-1]
        first = asked["rows_text"][0]
        assert above.startswith("seed-") and first.startswith("seed-"), (above, first)
        assert int(first.split()[0].removeprefix("seed-")) == (
            int(above.split()[0].removeprefix("seed-")) + 1
        ), (above, first)

        # Past the cap: no error, and never more than the tab has.
        everything = client.dump(tab, scrollback=1_000_000)
        assert everything["scrollback_rows"] == asked["scrollback_rows"]
        assert len(everything["scrollback_text"]) == everything["scrollback_rows"]
        assert everything["scrollback_rows"] <= 2000, everything["scrollback_rows"]
        assert everything["scrollback_text"][-50:] == asked["scrollback_text"]

        # Unasked: the count still comes back — a client learns there is
        # history without having to fetch any — but not a row of it.
        plain = client.dump(tab)
        assert "scrollback_text" not in plain, plain
        assert plain["scrollback_rows"] == asked["scrollback_rows"], plain

    env.stop_over_the_wire()


# ---------------------------------------------------------------------------
# 7. Perf budgets (plan 036 D9 / AC-6)
# ---------------------------------------------------------------------------


def measure_ready(env, client: Roost, tab: int) -> float:
    """Seconds from handshake-send to the READY tag landing.

    The terms are read before the window opens: `session.identify` is a
    fixture detail, not part of what a user waits for, which is the
    handshake and the stream behind it.
    """
    who = client.call("session.identify")
    conn = DataPlane(env.socket)
    try:
        started_at = time.monotonic()
        reply = conn.attach(tab, who["session_id"], who["libghostty_build"], take=True)
        assert reply.ok, (reply.code, reply.message)
        conn.read_until_ready(timeout=30.0)
        return time.monotonic() - started_at
    finally:
        conn.close()


def test_attaching_to_a_2000_line_tab_reaches_ready_fast(env):
    """The budget that makes an attach feel instant.

    Median of three, not a single sample: the first attach on a fresh
    process pays for page faults and a cold allocator, and a budget that
    a warm system meets is the one a user experiences.
    """
    started(env)

    with env.client() as client:
        project = first_project(client)
        tab = quiet_tab(client, project, env.launch_cwd)
        seed(client, tab, seed_bytes(2000))
        wait_dump_contains(client, tab, "seed-1999", timeout=60.0)

        samples = [measure_ready(env, client, tab) for _ in range(3)]

    median = statistics.median(samples)
    budget = scaled_timeout(READY_BUDGET)
    assert median < budget, (
        f"attach → READY median {median * 1000:.0f} ms over the {budget * 1000:.0f} ms "
        f"budget (samples {[round(s * 1000) for s in samples]} ms)"
    )
    print(f"\nattach→READY (2000 lines): median {median * 1000:.2f} ms, "
          f"samples {[round(s * 1000, 2) for s in samples]} ms")

    env.stop_over_the_wire()


def test_eight_concurrent_attaches_to_distinct_tabs_reach_ready(env):
    """Eight tabs, eight clients, at once.

    Distinct tabs on purpose: the snapshot semaphore bounds how many tabs
    encode at a time session-wide, so eight attaches to one tab would
    measure a queue behind a single encode rather than the concurrency
    the budget is about. The budget is the plan's single-attach 500 ms
    doubled — one whole second, which is what absorbs that semaphore's
    two waves.
    """
    started(env)

    with env.client() as client:
        project = first_project(client)
        tabs = []
        for index in range(8):
            tab = quiet_tab(client, project, env.launch_cwd)
            seed(client, tab, seed_bytes(200, prefix=f"t{index}"))
            tabs.append(tab)
        for index, tab in enumerate(tabs):
            wait_dump_contains(client, tab, f"t{index}-0199", timeout=60.0)

        # Read up front so the measured window is the data plane alone
        # and eight threads do not contend on one control connection.
        who = client.call("session.identify")

        elapsed: dict[int, float] = {}
        failures: list[Exception] = []
        barrier = threading.Barrier(len(tabs))

        def run(index: int, tab: int) -> None:
            conn = DataPlane(env.socket)
            try:
                barrier.wait(timeout=scaled_timeout(30.0))
                started_at = time.monotonic()
                reply = conn.attach(
                    tab, who["session_id"], who["libghostty_build"], take=True
                )
                assert reply.ok, (reply.code, reply.message)
                conn.read_until_ready(timeout=60.0)
                elapsed[index] = time.monotonic() - started_at
            except Exception as error:  # noqa: BLE001 — re-raised on the main thread
                failures.append(error)
            finally:
                conn.close()

        threads = [
            threading.Thread(target=run, args=(index, tab))
            for index, tab in enumerate(tabs)
        ]
        for thread in threads:
            thread.start()
        for thread in threads:
            thread.join(timeout=scaled_timeout(120.0))
            assert not thread.is_alive(), "a concurrent attach never finished"

    assert not failures, failures
    assert len(elapsed) == len(tabs), elapsed
    budget = scaled_timeout(CONCURRENT_READY_BUDGET)
    worst = max(elapsed.values())
    assert worst < budget, (
        f"the slowest of {len(elapsed)} concurrent attaches took {worst * 1000:.2f} ms, "
        f"over the {budget * 1000:.0f} ms budget "
        f"({sorted(round(v * 1000, 2) for v in elapsed.values())} ms)"
    )
    print(f"\n8 concurrent attach→READY: max {worst * 1000:.2f} ms, "
          f"all {sorted(round(v * 1000, 2) for v in elapsed.values())} ms")

    env.stop_over_the_wire()


def test_input_latency_holds_up_under_dump_load(env):
    """A keystroke's echo must not queue behind a control-plane read.

    The tab task serves `tab.dump` and the data plane's input from the
    same task, so a client hammering dumps is exactly the contention that
    would show up as typing lag. The pinned formula has an absolute floor
    as well as a ratio: a baseline near zero would otherwise make the
    ratio alone fire on scheduler noise.
    """
    started(env)

    with env.client() as client:
        project = first_project(client)
        tab = open_tab(client, project, env.launch_cwd, ["/bin/sh", "-c", "exec cat"])
        conn, _reply = attached(env, client, tab)
        conn.read_until_finish()
        drain_pending(conn)

        base = [round_trip(conn) for _ in range(32)]

        stop = threading.Event()
        # The load has to have STARTED before the "under load" samples
        # begin: a thread that is still connecting would let the first
        # samples ride an idle tab task and quietly flatter the p50.
        loading = threading.Event()
        hammering: list[Exception] = []
        dumps = 0

        def hammer() -> None:
            nonlocal dumps
            try:
                with env.client() as loader:
                    while not stop.is_set():
                        loader.dump(tab)
                        dumps += 1
                        loading.set()
            except (RoostError, OSError) as error:
                hammering.append(error)
                loading.set()

        loader = threading.Thread(target=hammer)
        loader.start()
        try:
            assert loading.wait(timeout=scaled_timeout(30.0)), (
                "the dump loader never completed its first tab.dump"
            )
            during = [round_trip(conn) for _ in range(32)]
        finally:
            stop.set()
            loader.join(timeout=scaled_timeout(30.0))
        assert not loader.is_alive(), "the dump loader never stopped"
        assert not hammering, hammering
        assert dumps > MIN_LOADER_DUMPS, (
            f"the loader served only {dumps} dumps during the measured window; "
            "the 'under load' samples were not actually under load"
        )
        conn.close()

    p50_base = statistics.median(base)
    p50_during = statistics.median(during)
    ceiling = max(3 * p50_base, p50_base + 0.020)
    print(f"\ninput latency p50: baseline {p50_base * 1000:.2f} ms, "
          f"under tab.dump load {p50_during * 1000:.2f} ms "
          f"(ceiling {ceiling * 1000:.2f} ms, {dumps} dumps served)")
    assert p50_during < ceiling, (
        f"input latency p50 rose to {p50_during * 1000:.2f} ms under load, past the "
        f"{ceiling * 1000:.2f} ms ceiling (baseline {p50_base * 1000:.2f} ms)"
    )

    env.stop_over_the_wire()


def drain_pending(conn: DataPlane, timeout: float = 0.5) -> None:
    """Read whatever is already on the wire, so a latency sample times
    the byte it sent rather than one that was already in flight."""
    while True:
        try:
            conn.read_frame(timeout=timeout)
        except TimeoutError:
            return


def round_trip(conn: DataPlane) -> float:
    """One `INPUT` byte, timed to the PTY frame that echoes it."""
    started_at = time.monotonic()
    conn.send_input(b"a", take=dataplane.TAKE_NONE)
    conn.read_frames_until(
        lambda f: f.frame_type == dataplane.FRAME_PTY,
        timeout=20.0,
        what="the echo of one input byte",
    )
    return time.monotonic() - started_at


# ---------------------------------------------------------------------------
# 8. Soak: a producer that floods and a client that stops reading
# ---------------------------------------------------------------------------


def test_a_slow_reader_is_cut_off_and_a_re_attach_succeeds(env):
    """A client that stops reading is severed, and the session shrugs.

    Three endings are legal here and the test accepts all three, because
    which one a run gets is a property of how fast the producer outran
    the socket, not of the server's correctness:

    * ERROR `overflow` — the forwarder was holding more than
      `FORWARDER_QUEUE_BYTES` for a peer that is not reading;
    * ERROR `desync` — the write stalled long enough that the tab's tee
      lapped the forwarder, which the design pins as **fatal** rather
      than skip-and-continue, because a client's terminal would
      otherwise silently diverge (a re-attach is the recovery, and the
      case below performs one);
    * EOF — the labeled final write was itself impossible, which the
      contract accepts wherever the peer's buffer is already full.

    On this hardware the producer is fast enough that `desync` is the
    usual outcome: the tee laps within milliseconds of the first stalled
    write, well before the 8 MiB queue cap can be reached. Both codes
    name the same event — this connection could not keep up and has been
    cut — so pinning only one of them would make the test a hardware
    speed check.

    What must NOT happen is unbounded growth, or a session left too sick
    to serve the next attach — so RSS is sampled through the flood and an
    immediate re-attach has to succeed.

    The non-reading window is the test condition, not synchronization:
    the client is *supposed* to stall, and the RSS sampler is what paces
    it.
    """
    launch = started(env)

    with env.client() as client:
        project = first_project(client)
        tab = flooding_tab(client, project, env.launch_cwd)
        wait_dump_contains(client, tab, "spam")

        conn, reply = attached(env, client, tab)
        assert reply.ok

        # Read nothing while the producer runs. Sampling every 250 ms
        # for a bounded window, exactly as the plan's soak specifies.
        peak = 0.0
        for _ in range(12):
            time.sleep(0.25)
            peak = max(peak, rss_mb(launch.verdict.pid))
        assert 0 < peak < RSS_CEILING_MB, f"session RSS peaked at {peak:.1f} MB"

        ending = conn.drain_to_close(timeout=60.0)
        assert ending.kind in {"error", "eof"}, ending
        if ending.kind == "error":
            assert ending.code in {"overflow", "desync"}, ending
        conn.close()

        # No thrash loop: the very next attach is served normally.
        again, reply = attached(env, client, tab)
        assert reply.ok
        again.read_until_ready(timeout=60.0)
        again.close()

        client.close_tab(tab)

    print(
        f"\nsoak: session RSS peak {peak:.1f} MB (ceiling {RSS_CEILING_MB:.0f} MB), "
        f"ended {ending.kind}{'/' + ending.code if ending.code else ''} "
        f"after {conn.pty_bytes} PTY bytes"
    )
    env.stop_over_the_wire()
