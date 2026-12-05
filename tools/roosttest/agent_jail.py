"""The `$HOME` jail every agent-hooks lane runs inside, and the jailed
UI launcher that runs inside it.

Extracted from `test_agent_hooks.py` so `test_host_client.py` can jail
the `roost-session` it spawns with the *same* helper rather than a second
copy of it (plan 046 §3.9). One implementation means one place where the
list of variables can go stale, and `assert_jailed` is the only thing
standing between a bug in the install engine and a developer's real
`~/.claude/settings.json`.

`jailed_ui` and its helpers followed the jail here for the same reason
(plan 064 C7): three modules launch a second, fully redirected Roost —
the startup-retire lanes, the host-client lane, and the Agent
Integration card lanes — and a launcher that drifted between copies
would be a launcher that stopped being jailed in one of them. It is also the ONE place in
the tree that sets `ROOST_AGENT_HOOKS_FORCE=1`, which lifts the install
engine's test-mode refusal; everything it can reach is inside the jail,
and `assert_jailed` on the merged environment is what says so.
"""

from __future__ import annotations

import contextlib
import json
import os
import platform
import shutil
import subprocess
import tempfile
from pathlib import Path

import ui
from client import Roost, RoostError, scaled_timeout
from util import REPO_ROOT, config_value


# Agent name → the environment variable that relocates its config dir.
# MIRRORS `roost_agent_install::home::config_dir_env`, where cursor has
# none; these four plus `HOME` make the jail complete.
AGENT_CONFIG_DIR_ENV = {
    "claude": "CLAUDE_CONFIG_DIR",
    "codex": "CODEX_HOME",
    "grok": "GROK_HOME",
    "opencode": "OPENCODE_CONFIG_DIR",
}

# The agents Roost connects, in `roost_agent_install::ALL_AGENTS` order:
# what `agent install --all` writes and the card has a row for.
CONNECTED_AGENTS = ("claude", "codex", "grok", "opencode")

# What an agent's own CLI keeps in its config directory, which Roost
# neither writes nor owns: a launch runs `claude plugin list --json` to
# read Claude's sideload policy, and Claude saves its state as it does.
AGENT_OWN_STATE = {"claude": {".claude.json", "backups"}}

# Every agent with an adapter, in `roost_agent_install::every_agent`
# order: the connected ones, then Cursor, retired (DL-38) but still
# installable by name for its legacy CLI.
INSTALLABLE_AGENTS = (*CONNECTED_AGENTS, "cursor")

# The variables §3.9 pins. `XDG_CONFIG_HOME` is belt and braces:
# Roost's own state record is `$HOME/.config/roost/agent-hooks.json`
# whatever XDG says, so `HOME` already covers it — but a future move to
# the XDG dir must not silently unjail this suite.
#
# `ROOST_CONFIG` is not belt and braces. The install engine *writes* the
# agent keys into `config.conf` — `Home::config_path` resolves it through
# the same `ROOST_CONFIG`-then-`$HOME` rule the UI uses — so a stray value
# in a developer's shell would send a retire's carry-over at their real
# config file while every other variable here stayed jailed.
JAIL_ENV_KEYS = ("HOME", "XDG_CONFIG_HOME", "ROOST_CONFIG", *AGENT_CONFIG_DIR_ENV.values())

# Checked only when set — see `Jail.assert_jailed` for why absence is
# safe for this one and for nothing else here.
OPTIONAL_JAIL_ENV_KEYS = ("ROOST_CONFIG",)


def make_private_runtime_dir(path: Path) -> None:
    """A private `XDG_RUNTIME_DIR` for a redirected UI, so its socket and
    single-instance locks cannot collide with the session UI's.

    On the Wayland lane that also moves the compositor out of reach —
    `WAYLAND_DISPLAY` is a socket *name*, resolved against
    `XDG_RUNTIME_DIR` — so the real one is linked back in. Without this
    the redirected UI would fail to open a window on the weston lane, and
    only there."""
    path.mkdir(parents=True, exist_ok=True)
    path.chmod(0o700)
    display = os.environ.get("WAYLAND_DISPLAY", "")
    if not display or os.path.isabs(display):
        return
    real = Path(os.environ.get("XDG_RUNTIME_DIR", "")) / display
    link = path / display
    if real.exists() and not link.exists():
        link.symlink_to(real)


class Jail:
    """A throwaway home with its own `config.conf`, its own agent config
    directories, and the environment that points every relevant tool at
    them."""

    def __init__(
        self,
        root,
        *,
        agent_hooks: "str | None" = None,
        present=INSTALLABLE_AGENTS,
    ):
        self.root = root.resolve()
        self.home = self.root / "home"
        self.config = self.home / ".config/roost/config.conf"
        self.record = self.home / ".config/roost/agent-hooks.json"
        self.state_dir = self.root / "state"
        self.runtime_dir = self.root / "run"
        # Created by whatever session binds it, as `$XDG_RUNTIME_DIR/<ns>`
        # would be.
        self.session_socket_dir = self.root / "sock"
        self.agent_dirs = {name: self.root / "agents" / name for name in AGENT_CONFIG_DIR_ENV}
        self.agent_dirs["cursor"] = self.home / ".cursor"
        # Distinct log file per launch, so a relaunch's boot output does
        # not overwrite the evidence of the launch before it.
        self.launches = 0

        for name in present:
            self.agent_dirs[name].mkdir(parents=True, exist_ok=True)
        self.state_dir.mkdir(parents=True, exist_ok=True)
        make_private_runtime_dir(self.runtime_dir)
        self.write_config(agent_hooks=agent_hooks)

        self.env = {
            "HOME": str(self.home),
            "XDG_CONFIG_HOME": str(self.home / ".config"),
            # The same file `HOME` already resolves to, said explicitly:
            # the retire and `agent set` write it, and a process that
            # reached it by a different rule than the one the jail asserts
            # on would write somewhere `assert_jailed` never looked.
            "ROOST_CONFIG": str(self.config),
            **{env: str(self.agent_dirs[name]) for name, env in AGENT_CONFIG_DIR_ENV.items()},
        }

    def write_config(self, *, agent_hooks: "str | None") -> None:
        """Seed this jail's `config.conf` with a legacy `agent-hooks`
        value. `None` leaves the key absent, the state a fresh machine
        starts in."""
        self.config.parent.mkdir(parents=True, exist_ok=True)
        self.config.write_text("" if agent_hooks is None else f"agent-hooks = {agent_hooks}\n")

    def read_key(self) -> "str | None":
        """This jail's `agent-hooks` value, or `None` if the key is
        absent."""
        return config_value(self.config, "agent-hooks")

    def read_integration(self) -> "str | None":
        """This jail's `agent-integration` value, or `None` if the key is
        absent."""
        return config_value(self.config, "agent-integration")

    def assert_jailed(self, env: dict) -> None:
        """Every jail variable is set, absolute, and inside this root.

        Run on the *merged* environment a spawn is about to get, right
        before the spawn. An assertion on `self.env` would prove only
        that the dict was built correctly.

        `ROOST_CONFIG` is the one variable allowed to be *absent*: unset
        means the config resolves through `HOME`, which is required and
        checked here — so absence is jailed by construction, and a
        launch that deliberately drops it (the `roostctl session start`
        shape, which inherits no override) stays inside the fence. What
        must never happen is a value pointing OUT of the jail, since the
        retire writes `config.conf` through exactly that rule."""
        for key in JAIL_ENV_KEYS:
            value = env.get(key)
            if value is None and key in OPTIONAL_JAIL_ENV_KEYS:
                continue
            assert value, f"{key} is not set: the jail is not in force"
            path = Path(value)
            assert path.is_absolute(), f"{key}={value} is not absolute"
            assert path.resolve().is_relative_to(self.root), (
                f"{key}={value} escapes the jail at {self.root}"
            )

    def assert_no_agent_file(self) -> None:
        """No state record, and nothing of Roost's in any agent's config
        directory."""
        assert not self.record.exists(), "the state record was written"
        for agent, directory in self.agent_dirs.items():
            if not directory.exists():
                continue
            own = AGENT_OWN_STATE.get(agent, set())
            contents = sorted(p.name for p in directory.iterdir() if p.name not in own)
            assert contents == [], f"{agent}'s config dir was written: {contents}"

    def read_record(self) -> dict:
        return json.loads(self.record.read_text())

    def owned_files(self, agent: str) -> list:
        """The files the state record says Roost wrote for `agent` — read
        back rather than hardcoded here, so the five per-agent layouts
        live in exactly one place (the install crate)."""
        return [Path(p) for p in self.read_record()[agent]["files"]]


def jailed_ui_env(jail: Jail, *, force: bool = True, extra: "dict | None" = None) -> dict:
    """The environment a jailed UI launch gets: the agent jail, XDG dirs
    and a session socket dir inside it (so the socket, the log, the caches
    and any session it reaches land there too), and the two variables that
    let the install engine run under `ROOST_TEST_MODE`.

    `force=False` drops `ROOST_AGENT_HOOKS_FORCE`, leaving the harness
    fence in force — the shape every OTHER lane in this suite runs in,
    and the one case that has to prove a test-mode UI asks nothing and
    writes nothing.

    `extra` carries a case's own test-mode seams. Applied last, but it
    may not touch a jail variable — `assert_jailed` runs on the result
    at every spawn, so an escape would be caught, and this says it
    plainly here rather than leaving it to that."""
    env = {**os.environ}
    # Same list `ui.launch` strips, and for the same reason: per-tab
    # values Roost injects itself, plus the selectors set explicitly
    # below. Stripped first so the explicit values cannot be undone.
    for leaked in ui._UI_ENV_SANITIZE:
        env.pop(leaked, None)
    env.update(jail.env)
    env.update(
        {
            "XDG_RUNTIME_DIR": str(jail.runtime_dir),
            "XDG_DATA_HOME": str(jail.home / ".local/share"),
            "XDG_STATE_HOME": str(jail.home / ".local/state"),
            "XDG_CACHE_HOME": str(jail.home / ".cache"),
            ui.SESSION_SOCKET_DIR_ENV: str(jail.session_socket_dir),
            "ROOST_BUNDLE_PROFILE": ui.TARGET_SPECS["iced"].profile,
            "ROOST_CONFIG": str(jail.config),
            "ROOST_STATE_DIR": str(jail.state_dir),
            "ROOST_TEST_MODE": "1",
            "RUST_LOG": os.environ.get("RUST_LOG", "warn") + ",roost_iced=info",
        }
    )
    if force:
        # The one place in the tree that lifts the install engine's
        # test-mode refusal. Everything it can reach is in the jail.
        env["ROOST_AGENT_HOOKS_FORCE"] = "1"
    else:
        env.pop("ROOST_AGENT_HOOKS_FORCE", None)
    for key, value in (extra or {}).items():
        assert key not in JAIL_ENV_KEYS, f"{key} is the jail's to set, not a case's"
        env[key] = value
    return ui.pin_user_runtime_dir(env)


def jailed_socket(jail: Jail) -> Path:
    """Where a UI launched with `jailed_ui_env` binds. MIRRORS
    `ui.socket_path`, rooted in the jail rather than in `$HOME` /
    `$XDG_RUNTIME_DIR`."""
    spec = ui.TARGET_SPECS["iced"]
    if platform.system() == "Darwin":
        return jail.home / f"Library/Caches/{spec.mac_label}/roost.sock"
    return jail.runtime_dir / spec.linux_namespace / "roost.sock"


@contextlib.contextmanager
def jailed_ui(jail: Jail, *, force: bool = True, extra_env: "dict | None" = None):
    """Launch a jailed iced UI, yield `(process, log path)`, and stop it.

    Teardown waits for the process to *exit* before the caller's
    assertions run against the jail. That is what makes "nothing was
    written" an assertion rather than a race: a dead process has no more
    writes left in it."""
    binary, explicit = ui.rust_binary_path("iced")
    if not binary.is_file():
        if explicit:
            # Imported here, not at the top: `session.py` imports this
            # module, and `roosttest_unit` imports that under a bare
            # `python3` with no test dependencies installed.
            import pytest

            pytest.skip(f"explicit iced binary does not exist: {binary}")
        subprocess.run(["cargo", "build", "-p", "roost-iced"], cwd=REPO_ROOT, check=True)

    env = jailed_ui_env(jail, force=force, extra=extra_env)
    jail.assert_jailed(env)
    log = jail.root / f"ui-{jail.launches}.log"
    jail.launches += 1
    with open(log, "wb") as handle:
        proc = subprocess.Popen(
            [str(binary)],
            cwd=REPO_ROOT,
            env=env,
            stdout=handle,
            stderr=subprocess.STDOUT,
            start_new_session=True,
        )
    try:
        yield proc, log
    except BaseException:
        # pytest shows a failing test's stdout: the jail is gone by the
        # time anyone reads CI, so its UI log and config go there.
        tail = log.read_text(errors="replace").splitlines()[-80:] if log.exists() else []
        config = jail.config.read_text() if jail.config.exists() else "<absent>"
        print(f"--- {jail.config}\n{config}--- {log} (last 80 lines)\n" + "\n".join(tail))
        raise
    finally:
        if proc.poll() is None:
            proc.terminate()
        try:
            proc.wait(timeout=scaled_timeout(20))
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait(timeout=scaled_timeout(10))


def wait_for_jailed_window(jail: Jail, proc, log: Path) -> None:
    """Block until the jailed UI has a window on screen.

    `app.screenshot` is answered only once `window_id` is set, and that
    happens inside the same `window_opened` handler that starts the agent
    retire — *before* it returns. So a screenshot that comes back proves
    the retire has been started."""
    sock = jailed_socket(jail)

    def windowed() -> bool:
        if proc.poll() is not None:
            raise AssertionError(
                f"jailed UI exited {proc.returncode} before opening a window:\n"
                f"{log.read_text(errors='replace')}"
            )
        if not sock.exists():
            return False
        try:
            with Roost(str(sock), timeout=scaled_timeout(10)) as roost:
                roost.screenshot()
            return True
        except (OSError, RoostError):
            return False

    Roost._wait(windowed, 60.0, f"the jailed UI to open a window ({sock})")


def wait_for_log_line(log: Path, needle: str, what: str) -> str:
    """Block until a line of the jailed UI's log contains `needle`, and
    return that line.

    The log is how this module reads the status banner. No IPC op
    carries it — `app.*` exposes the menu, the dialogs and the sidebar's
    last-rendered rows, and `tab.dump` is the terminal grid; the
    transient line is drawn straight from `App::status` in `view` and is
    exposed nowhere else — so a test that wants to know what the banner
    says has the UI's own log and nothing better."""
    found: list[str] = []

    def seen() -> bool:
        for line in log.read_text(errors="replace").splitlines():
            if needle in line:
                found.append(line)
                return True
        return False

    Roost._wait(seen, 30.0, what)
    return found[0]
