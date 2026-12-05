"""One agent coordinating others through `roostctl` (plan 092 D2, D4; plan 093
D2, D4): `wait` over several tabs, and `tab prompt`'s refusal of a tab
waiting on a person, its `--file`, its paste of a multi-line prompt, and its
`closed` for a tab that goes away.

Every case drives the built `roostctl` as a coordinator would, against one
of the two terminals that can own a tab, as one lane of the `lane` fixture
(the `test_program_status.py` arrangement):

* `session` — a tab inside a real `roost-session` (marked `session_daemon`,
  so it runs in `make e2e-session`);
* `iced` — an in-process tab inside the harness UI (unmarked, so it runs in
  the iced lanes, which deselect the daemon markers).

Tabs are parked on a child that never writes, and moved between states by
feeding them OSC 7501 program-status records with `tab.feed_pty_bytes`
(`ROOST_TEST_MODE=1`). What `tab prompt` wrote is read back with
`tab.capture_pty_input` on a session, whose tab task taps `tab.write`. The
in-process UI's tap sits on the UI's own input queue, which `tab.write`
bypasses (it goes straight to the PTY supervisor), so there the prompt goes
to a child that puts its terminal in raw mode and prints every byte it has
read so far, read back through `tab.dump`. Because that child prints after
each read, the iced lane is where an Enter arriving in a later read than
the prompt is shown; a session's tap joins the writes. Condition waits only.
"""

from __future__ import annotations

import base64
import contextlib
import json
import os
import subprocess
import sys
import tempfile
import time
from dataclasses import dataclass
from pathlib import Path
from typing import Callable, Iterator

import pytest
import session as sessionlib
import ui
import util
from client import Roost, scaled_timeout

COLS, ROWS = 80, 24
QUIET_ARGV = ["/bin/sh", "-c", "exec sleep 300"]

# Raw mode, so the line discipline neither echoes nor rewrites a byte, then
# after every read the whole input so far as hex: `@@in:<hex>@@` appears
# only when the input is exactly those bytes, nothing before them.
ECHO_INPUT = """
import os, tty
tty.setraw(0)
seen = b""
os.write(1, b"@@ready@@\\r\\n")
while True:
    chunk = os.read(0, 4096)
    if not chunk:
        break
    seen += chunk
    os.write(1, b"@@in:" + seen.hex().encode() + b"@@\\r\\n")
"""
# Wide enough that the longest marker a case waits for stays on one row.
ECHO_COLS = 200


def osc7501(**fields: str) -> bytes:
    """One OSC 7501 report. `msg` is base64 on the wire."""
    parts = []
    for key, value in fields.items():
        if key == "msg":
            value = base64.b64encode(value.encode()).decode("ascii")
        parts.append(f"{key}={value}")
    return f"\x1b]7501;{':'.join(parts)}\x1b\\".encode()


WORKING = osc7501(state="working", app="claude-code", msg="thinking")
DONE = osc7501(state="done", app="claude-code", msg="finished")
TRUST = osc7501(state="blocked", kind="permission", app="claude-code", msg="Trust this folder?")


@dataclass
class Lane:
    """A client on the socket that owns the tabs, that socket for
    `roostctl --socket`, and how to open a tab no child writes to."""

    name: str
    client: Roost
    socket: str
    quiet_tab: Callable[[], int]
    # A tab whose input a case can read back, and how: `received(tab,
    # want)` returns once the tab has been sent exactly `want` and nothing
    # else, and fails otherwise.
    input_tab: Callable[[], int]
    received: Callable[[int, bytes], None]

    def fed(self, tab: int, data: bytes) -> dict:
        """Feed `data`, fence on the tab, and return the tab as listed."""
        self.client.tab_feed_pty_bytes(tab, data)
        self.client.dump(tab)
        listed = self.client.tab(tab)
        assert listed is not None, f"tab {tab} is gone"
        return listed

    def argv(self, *args: str) -> list[str]:
        return [util.roostctl_path(), "--socket", self.socket, *args]


def roostctl_env() -> dict[str, str]:
    """Nothing of the runner's but `PATH` and `HOME`: no `ROOST_SOCKET` or
    `ROOST_TAB_ID` from an enclosing Roost reaches the command."""
    return {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "HOME": str(Path.home()),
    }


def run(lane: Lane, *args: str, stdin: str | None = None) -> subprocess.CompletedProcess:
    return subprocess.run(
        lane.argv(*args),
        env=roostctl_env(),
        input=stdin,
        capture_output=True,
        text=True,
        timeout=scaled_timeout(60.0),
    )


@contextlib.contextmanager
def started(lane: Lane, *args: str) -> Iterator[subprocess.Popen]:
    """`roostctl <args>` running in the background, killed if a case
    leaves it running."""
    proc = subprocess.Popen(
        lane.argv(*args),
        env=roostctl_env(),
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    try:
        yield proc
    finally:
        if proc.poll() is None:
            proc.kill()
        proc.communicate()


def finished(proc: subprocess.Popen) -> tuple[int, str, str]:
    out, err = proc.communicate(timeout=scaled_timeout(60.0))
    return proc.returncode, out, err


def error_code(stderr: str) -> str:
    return json.loads(stderr)["error"]["code"]


def captured(client: Roost, tab: int, want: bytes) -> bytes:
    """Everything queued onto the tab's input until it reads `want`."""
    seen = bytearray()

    def arrived() -> bool:
        seen.extend(client.tab_capture_pty_input(tab, drain=True))
        return bytes(seen) == want

    with contextlib.suppress(TimeoutError):
        sessionlib.wait_until(arrived, 10.0, f"tab {tab}'s input to read {want!r}")
    return bytes(seen)


@pytest.fixture(
    params=[
        pytest.param("session", marks=pytest.mark.session_daemon),
        "iced",
    ]
)
def lane(request):
    if request.param == "session":
        yield from _session_lane()
    else:
        yield from _iced_lane(request.getfixturevalue("roost"), request.getfixturevalue("project"))


def _session_lane():
    env = sessionlib.make_env()
    try:
        launch = env.start_daemonized(ROOST_TEST_MODE="1")
        assert launch.returncode == 0, f"start failed: {launch.stdout!r} / {launch.stderr!r}"
        assert launch.verdict.kind == "ready", launch.verdict
        env.wait_answering()
        with env.client() as client:
            project = int(client.list()[0]["id"])

            def open_quiet() -> int:
                return client.open_tab(
                    project, cwd=str(env.launch_cwd), cols=COLS, rows=ROWS, argv=QUIET_ARGV
                )

            def received(tab: int, want: bytes) -> None:
                assert captured(client, tab, want) == want

            yield Lane("session", client, str(env.socket), open_quiet, open_quiet, received)
            client.call("session.stop")
    finally:
        env.teardown()


def _iced_lane(roost: Roost, project: int):
    if roost.identify().get("local_backend", "in-process") != "in-process":
        pytest.skip("an in-process tab needs a UI on `local-backend = in-process`")
    if not ui.test_mode_active():
        pytest.skip("feeding a tab's output needs a UI launched with ROOST_TEST_MODE=1")

    def open_quiet() -> int:
        tab = roost.open_tab(project, cwd="/tmp", cols=COLS, rows=ROWS, argv=QUIET_ARGV)
        util.wait_tab_attached(roost, tab)
        return tab

    def open_echo() -> int:
        argv = [sys.executable, "-I", "-c", ECHO_INPUT]
        tab = roost.open_tab(project, cwd="/tmp", cols=ECHO_COLS, rows=ROWS, argv=argv)
        util.wait_tab_attached(roost, tab)
        roost.wait_text(tab, "@@ready@@", timeout=15.0)
        # Records decide the tab's state, so nothing the child does
        # makes it read `running` and skip `tab prompt`'s gate.
        roost.tab_feed_pty_bytes(tab, DONE)
        roost.dump(tab)
        return tab

    def received(tab: int, want: bytes) -> None:
        roost.wait_text(tab, f"@@in:{want.hex()}@@", timeout=10.0)

    yield Lane("iced", roost, str(ui.socket_path("iced")), open_quiet, open_echo, received)


# ---------------------------------------------------------------------------
# `wait` over several tabs
# ---------------------------------------------------------------------------


def test_a_wait_over_two_tabs_ends_at_the_one_that_changes(lane):
    first, second = lane.quiet_tab(), lane.quiet_tab()
    assert lane.fed(first, WORKING)["state"] == "running"
    assert lane.fed(second, WORKING)["state"] == "running"
    wait = [
        "wait", "--tab", f"{first},{second}", "--state", "idle", "--state", "needs_input",
        "--gone", "--json", "--timeout", str(scaled_timeout(60.0)),
    ]
    with started(lane, *wait) as proc:
        assert lane.fed(second, TRUST)["state"] == "needs_input"
        changed = time.monotonic()
        exit_code, out, err = finished(proc)
    assert exit_code == 0, (out, err)
    assert time.monotonic() - changed < scaled_timeout(5.0)
    done = json.loads(out)
    assert done["tab_id"] == str(second), done
    assert done["reason"] == "state", done
    assert done["satisfied"]["state"] == "needs_input", done
    tabs = done["tabs"]
    assert [tab["tab_id"] for tab in tabs] == [str(first), str(second)], done
    assert (tabs[0]["state"], tabs[0]["lifecycle"]) == ("running", "working"), done
    assert tabs[1]["exists"] is True, done
    assert tabs[1]["lifecycle"] == "waiting", done
    assert tabs[1]["status"] == {
        "state": "blocked", "kind": "permission", "msg": "Trust this folder?",
    }, done
    assert isinstance(tabs[1]["last_report_age_s"], int), done
    assert tabs[1]["last_report_age_s"] >= 0, done


def test_a_tab_that_already_qualifies_ends_the_wait_at_once(lane):
    first, second = lane.quiet_tab(), lane.quiet_tab()
    assert lane.fed(first, DONE)["state"] == "idle"
    assert lane.fed(second, WORKING)["state"] == "running"
    conditions = ["--state", "idle", "--state", "needs_input", "--gone", "--timeout", "0"]
    reply = run(lane, "wait", "--tab", f"{first},{second}", *conditions, "--json")
    assert reply.returncode == 0, (reply.stdout, reply.stderr)
    done = json.loads(reply.stdout)
    assert (done["tab_id"], done["reason"]) == (str(first), "state"), done
    assert len(done["tabs"]) == 2, done

    plain = run(lane, "wait", "--tab", f"{second},{first}", *conditions)
    assert plain.returncode == 0, (plain.stdout, plain.stderr)
    assert plain.stdout == f"tab {first}: idle\n"


def test_closing_a_watched_tab_ends_the_wait_as_gone(lane):
    first, second = lane.quiet_tab(), lane.quiet_tab()
    lane.fed(first, WORKING)
    lane.fed(second, WORKING)
    wait = [
        "wait", "--tab", f"{first},{second}", "--state", "idle", "--gone", "--json",
        "--timeout", str(scaled_timeout(60.0)),
    ]
    with started(lane, *wait) as proc:
        lane.client.close_tab(second)
        exit_code, out, err = finished(proc)
    assert exit_code == 0, (out, err)
    done = json.loads(out)
    assert (done["tab_id"], done["reason"]) == (str(second), "gone"), done
    assert done["satisfied"]["gone"] is True, done
    assert done["tabs"][1]["exists"] is False, done
    assert done["tabs"][0]["state"] == "running", done


def test_a_timeout_over_two_tabs_names_each_with_its_state(lane):
    tab = lane.quiet_tab()
    lane.fed(tab, WORKING)
    missing = tab + 100_000
    reply = run(lane, "wait", "--tab", f"{tab},{missing}", "--state", "idle", "--timeout", "0")
    assert reply.returncode == 4, (reply.stdout, reply.stderr)
    assert reply.stdout == ""
    assert f"waiting for tabs {tab} (running), {missing} (closed)" in reply.stderr


# ---------------------------------------------------------------------------
# `tab prompt`
# ---------------------------------------------------------------------------


def test_prompt_refuses_a_tab_waiting_on_a_person_unless_forced(lane):
    tab = lane.input_tab()
    assert lane.fed(tab, TRUST)["state"] == "needs_input"
    lane.client.tab_capture_pty_input(tab, drain=True)

    refused = run(
        lane, "--json", "tab", "prompt", "--tab", str(tab), "--timeout", "10", "refused-prompt",
    )
    assert refused.returncode == 1, (refused.stdout, refused.stderr)
    assert error_code(refused.stderr) == "blocked", refused.stderr
    assert "permission: Trust this folder?" in refused.stderr

    # Nothing starts a turn in this tab, so the forced prompt goes in and
    # then stalls at the activity gate. `received` holds only when the
    # forced prompt is ALL the tab was sent, so it also proves the refused
    # one wrote nothing.
    forced = run(
        lane, "--json", "tab", "prompt", "--tab", str(tab), "--force",
        "--activity-timeout", "1", "--timeout", str(scaled_timeout(30.0)), "hello",
    )
    assert forced.returncode == 4, (forced.stdout, forced.stderr)
    assert error_code(forced.stderr) == "stalled", forced.stderr
    lane.received(tab, b"hello\r")


def test_dump_reports_the_tabs_bracketed_paste_mode(lane):
    tab = lane.quiet_tab()
    assert lane.client.dump(tab)["bracketed_paste"] is False
    lane.fed(tab, b"\x1b[?2004h")
    assert lane.client.dump(tab)["bracketed_paste"] is True
    lane.fed(tab, b"\x1b[?2004l")
    assert lane.client.dump(tab)["bracketed_paste"] is False


def test_prompt_file_delivers_a_multi_line_prompt(lane):
    """With bracketed paste off, as no child here turns it on, the prompt
    goes in raw."""
    tab = lane.input_tab()
    lane.client.tab_capture_pty_input(tab, drain=True)
    want = b"first line\nsecond line\n\nfourth line\r"
    budget = ["--activity-timeout", "1", "--timeout", str(scaled_timeout(30.0))]
    with tempfile.TemporaryDirectory(prefix="roost-brief-") as root:
        brief = Path(root) / "brief.md"
        brief.write_bytes(b"first line\r\nsecond line\n\nfourth line\n")
        reply = run(lane, "--json", "tab", "prompt", "--tab", str(tab), *budget, "--file", str(brief))
    assert reply.returncode == 4, (reply.stdout, reply.stderr)
    assert error_code(reply.stderr) == "stalled", reply.stderr
    lane.received(tab, want)

    tab = lane.input_tab()
    lane.client.tab_capture_pty_input(tab, drain=True)
    piped = run(
        lane, "--json", "tab", "prompt", "--tab", str(tab), *budget, "--file", "-",
        stdin="first line\nsecond line\n\nfourth line\n",
    )
    assert piped.returncode == 4, (piped.stdout, piped.stderr)
    lane.received(tab, want)


def test_prompt_pastes_a_multi_line_prompt_when_the_program_asks_for_it(lane):
    tab = lane.input_tab()
    lane.fed(tab, b"\x1b[?2004h")
    assert lane.client.dump(tab)["bracketed_paste"] is True
    lane.client.tab_capture_pty_input(tab, drain=True)
    reply = run(
        lane, "--json", "tab", "prompt", "--tab", str(tab), "--activity-timeout", "1",
        "--timeout", str(scaled_timeout(30.0)), "first line\r\nsecond line",
    )
    assert reply.returncode == 4, (reply.stdout, reply.stderr)
    assert error_code(reply.stderr) == "stalled", reply.stderr
    paste = b"\x1b[200~first line\nsecond line\x1b[201~"
    if lane.name == "iced":
        # A line for the paste alone: a read ended at the paste's end, and
        # the Enter came in a later one.
        lane.client.wait_text(tab, f"@@in:{paste.hex()}@@", timeout=10.0)
    lane.received(tab, paste + b"\r")


def test_prompt_ends_closed_when_its_tab_goes_away(lane):
    tab = lane.input_tab()
    lane.client.tab_capture_pty_input(tab, drain=True)
    prompt = [
        "--json", "tab", "prompt", "--tab", str(tab), "--activity-timeout", "60",
        "--timeout", "60", "hello",
    ]
    with started(lane, *prompt) as proc:
        lane.received(tab, b"hello\r")
        lane.client.close_tab(tab)
        closed = time.monotonic()
        exit_code, out, err = finished(proc)
    assert time.monotonic() - closed < scaled_timeout(5.0)
    assert exit_code == 1, (out, err)
    assert error_code(err) == "closed", err
    assert f"tab {tab} closed before it reached running" in err, err
