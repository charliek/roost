"""Thin JSON-IPC client for a running Roost UI (Mac or Iced).

Speaks the newline-delimited JSON protocol directly over the Unix socket
— the same contract `roostctl` uses (see docs/reference/ipc.md). Tests
drive the app through this and assert by reading back via `tab.list` /
`tab.dump`, so they exercise exactly the op set users drive (the north
star). No `roostctl` subprocess on the hot path; ids are string-wrapped
int64 on the wire and surfaced as plain ints here.
"""

from __future__ import annotations

import base64
import json
import math
import os
import socket
import time

# E2E timeouts are tuned for a fast dev box; shared CI runners (especially
# the macos-latest GUI session) are slower and variable. Scale every wait
# from one knob so CI can buy headroom without editing each call site.
# Default 1.0 = unchanged locally; CI sets ROOST_TEST_TIMEOUT_SCALE=3.
_TIMEOUT_SCALE = float(os.environ.get("ROOST_TEST_TIMEOUT_SCALE", "1.0"))


def scaled_timeout(timeout: float) -> float:
    return timeout * _TIMEOUT_SCALE


class RoostError(Exception):
    """A server error envelope (`ok: false`) or a transport failure."""

    def __init__(self, code: str, message: str):
        super().__init__(f"{code}: {message}")
        self.code = code
        self.message = message


class Timeout(RoostError):
    def __init__(self, message: str):
        super().__init__("timeout", message)


class Roost:
    _timeout: float | None = None
    _deadline: float | None = None

    def __init__(self, socket_path: str, timeout: float | None = None,
                 deadline: float | None = None):
        """`timeout` bounds each socket operation; `deadline`, when given,
        bounds each `call` as a whole — a reply trickling in under `timeout`
        a chunk at a time cannot outlast it. A call past its deadline raises
        `Timeout` and closes the client."""
        self.path = str(socket_path)
        self._next_id = 0
        self._buf = b""
        self._timeout = timeout
        self._deadline = deadline
        self._sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self._sock.settimeout(timeout)
        self._sock.connect(self.path)

    # -- lifecycle --------------------------------------------------------
    def close(self) -> None:
        try:
            self._sock.close()
        except OSError:
            pass

    def __enter__(self) -> "Roost":
        return self

    def __exit__(self, *_exc) -> None:
        self.close()

    # -- transport --------------------------------------------------------
    def call(self, op: str, params: dict | None = None) -> dict:
        """Send one request, return its `result` dict, raise on error."""
        self._next_id += 1
        req = {"id": str(self._next_id), "op": op, "params": params or {}}
        ends = None
        if self._deadline is not None:
            ends = time.monotonic() + self._deadline
            self._sock.settimeout(
                self._deadline if self._timeout is None else min(self._deadline, self._timeout)
            )
        self._sock.sendall((json.dumps(req) + "\n").encode())
        resp = json.loads(self._readline(ends))
        if not resp.get("ok"):
            err = resp.get("error") or {}
            raise RoostError(err.get("code", "unknown"), err.get("message", ""))
        return resp.get("result") or {}

    def _readline(self, ends: float | None = None) -> str:
        while b"\n" not in self._buf:
            by_deadline = False
            if ends is not None:
                remaining = ends - time.monotonic()
                if remaining <= 0:
                    raise self._past_deadline()
                by_deadline = self._timeout is None or remaining <= self._timeout
                self._sock.settimeout(remaining if by_deadline else self._timeout)
            try:
                chunk = self._sock.recv(1 << 16)
            except socket.timeout:
                if by_deadline:
                    raise self._past_deadline() from None
                raise
            if not chunk:
                raise RoostError("disconnected", "socket closed mid-response")
            self._buf += chunk
        line, self._buf = self._buf.split(b"\n", 1)
        return line.decode()

    def _past_deadline(self) -> Timeout:
        """The reply may still arrive, and nothing matches a reply to its
        request's id, so the connection goes with the call: a late reply
        must not read as the next call's."""
        self._buf = b""
        self.close()
        return Timeout(f"no complete reply from {self.path} within {self._deadline}s")

    # -- ops --------------------------------------------------------------
    def identify(self) -> dict:
        r = self.call("identify")
        return {**r, "active_project_id": int(r["active_project_id"]),
                "active_tab_id": int(r["active_tab_id"])}

    def list(self) -> list[dict]:
        """Projects (each with its `tabs`). There is no `project.list`
        op — `tab.list` is the workspace snapshot."""
        return self.call("tab.list")["projects"]

    def tabs(self) -> list[dict]:
        return [t for p in self.list() for t in p["tabs"]]

    def tab(self, tab_id: int) -> dict | None:
        return next((t for t in self.tabs() if int(t["id"]) == tab_id), None)

    def create_project(self, name: str = "", cwd: str = "") -> int:
        return int(self.call("project.create", {"name": name, "cwd": cwd})["project"]["id"])

    def ensure_project(self, name: str, cwd: str | None = None) -> dict:
        """`project.ensure`'s whole result: `project` and `created`."""
        params = {"name": name}
        if cwd is not None:
            params["cwd"] = cwd
        return self.call("project.ensure", params)

    def delete_project(self, project_id: int) -> None:
        self.call("project.delete", {"project_id": str(project_id)})

    def open_tab(self, project_id: int, cwd: str = "", title: str = "",
                 cols: int = 80, rows: int = 24,
                 argv: list[str] | None = None,
                 activate: bool | None = None,
                 cwd_from_tab: int | None = None,
                 env: dict[str, str] | None = None,
                 origin: dict[str, str | None] | None = None) -> int:
        params = {"project_id": str(project_id), "cwd": cwd,
                  "title": title, "cols": cols, "rows": rows}
        if argv:
            params["argv"] = argv
        if activate is not None:
            params["activate"] = activate
        if cwd_from_tab is not None:
            params["cwd_from_tab"] = str(cwd_from_tab)
        if env is not None:
            params["env"] = env
        if origin is not None:
            params["origin"] = origin
        r = self.call("tab.open", params)
        return int(r["tab"]["id"])

    def close_tab(self, tab_id: int) -> None:
        self.call("tab.close", {"tab_id": str(tab_id)})

    def close_tab_if_present(self, tab_id: int) -> None:
        """Cleanup close: a tab that is already gone is closed (#656)."""
        try:
            self.close_tab(tab_id)
        except RoostError as err:
            if err.code != "not-found":
                raise

    def focus(self, tab_id: int) -> None:
        self.call("tab.focus", {"tab_id": str(tab_id)})

    def set_state(self, tab_id: int, state: str) -> None:
        self.call("tab.set_state", {"tab_id": str(tab_id), "state": state})

    def set_hook_active(self, tab_id: int, active: bool) -> None:
        """Deprecated alias for `tab.agent_report` (plan 002 §3.6):
        `True` claims ownership as source `legacy`, `False` releases it.
        Kept because installed hook scripts still call it."""
        self.call("tab.set_hook_active", {"tab_id": str(tab_id), "active": active})

    def agent_report(
        self,
        tab_id: int,
        source: str,
        ownership_action: str,
        *,
        session_id: str = "",
        lifecycle: str | None = None,
        lifecycle_if: list[str] | None = None,
        attention: str = "preserve",
        severity: str = "info",
        title: str = "",
        body: str = "",
        detail: str = "",
        metadata: dict[str, str] | None = None,
    ) -> dict:
        """`tab.agent_report` — the one op every agent adapter writes
        through. Returns `{accepted: bool, tab: {...}}`; `accepted` is
        False when the report lost the `(source, session_id)` ownership
        check. `ownership_action` is `claim|preserve|release`;
        `attention` is `set|clear|preserve` (`set` requires title+body);
        `lifecycle` omitted means "leave unchanged".

        `lifecycle_if` guards the `lifecycle` patch and any
        `attention="set"` on the tab's CURRENT lifecycle: outside the
        set both are dropped while the report is still accepted."""
        params: dict = {
            "tab_id": str(tab_id),
            "source": source,
            "session_id": session_id,
            "ownership_action": ownership_action,
            "attention": attention,
            "severity": severity,
            "title": title,
            "body": body,
            "detail": detail,
            "metadata": metadata or {},
        }
        if lifecycle is not None:
            params["lifecycle"] = lifecycle
        if lifecycle_if is not None:
            params["lifecycle_if"] = lifecycle_if
        return self.call("tab.agent_report", params)

    # -- agent axes (read back off `tab.list`) ----------------------------
    # `state` / `hook_active` are derived projections; these are the
    # independent axes they're derived from (plan 002 §3.1), so a test can
    # tell "the agent says waiting" from "the shell has a foreground job".

    def shell_state(self, tab_id: int) -> str:
        """`unknown` | `at_prompt` | `foreground_process` (OSC 133)."""
        return (self.tab(tab_id) or {}).get("shell_state", "")

    def agent_lifecycle(self, tab_id: int) -> str:
        """`inactive` | `working` | `waiting` | `finished` | `failed`."""
        return (self.tab(tab_id) or {}).get("agent_lifecycle", "")

    def ownership(self, tab_id: int) -> dict | None:
        """`{source, session_id, last_event_at, detail, metadata}`, or
        None when no agent owns the tab (the field is omitted then)."""
        return (self.tab(tab_id) or {}).get("ownership")

    def hook_active(self, tab_id: int) -> bool:
        return bool((self.tab(tab_id) or {}).get("hook_active"))

    def has_notification(self, tab_id: int) -> bool:
        return bool((self.tab(tab_id) or {}).get("has_notification"))

    def password_input(self, tab_id: int) -> bool:
        """Omitted while false, so a missing key — a pre-074 session's
        tabs included — reads as not at a prompt."""
        return bool((self.tab(tab_id) or {}).get("password_input"))

    def set_title(self, tab_id: int, title: str) -> None:
        self.call("tab.set_title", {"tab_id": str(tab_id), "title": title})

    def resize(self, tab_id: int, cols: int, rows: int) -> None:
        self.call("tab.resize", {"tab_id": str(tab_id), "cols": cols, "rows": rows})

    def rename_project(self, project_id: int, name: str) -> None:
        self.call("project.rename", {"project_id": str(project_id), "name": name})

    # Both reorder ops take bare ids or, on a UI socket, the
    # host-qualified `h<incarnation>.<id>` keys `sidebar_dump()["hosts"]`
    # hands out — one op, one spelling per instance (plan 044 §3.1 d6).
    def reorder_projects(self, project_ids: list[int | str]) -> None:
        self.call(
            "project.reorder",
            {"project_ids": [str(project_id) for project_id in project_ids]},
        )

    def reorder_tabs(self, project_id: int | str, tab_ids: list[int | str]) -> None:
        self.call("tab.reorder", {"project_id": str(project_id),
                                  "tab_ids": [str(t) for t in tab_ids]})

    def project(self, project_id: int) -> dict | None:
        return next((p for p in self.list() if int(p["id"]) == project_id), None)

    def project_tab_ids(self, project_id: int) -> list[int]:
        p = self.project(project_id)
        return [int(t["id"]) for t in (p["tabs"] if p else [])]

    def notify(self, tab_id: int, title: str, body: str = "") -> None:
        self.call("notification.create", {"tab_id": str(tab_id), "title": title, "body": body})

    def clear_notification(self, tab_id: int) -> None:
        self.call("tab.clear_notification", {"tab_id": str(tab_id)})

    def send(self, tab_id: int, data: bytes | str) -> None:
        """Write bytes into a tab's PTY input."""
        if isinstance(data, str):
            data = data.encode()
        params = {"tab_id": str(tab_id), "data": base64.b64encode(data).decode()}
        self.call("tab.write", params)

    def run(self, tab_id: int, command: str, ready_timeout: float = 5.0) -> None:
        """Wait for the shell prompt, then send `command` + Enter.

        Sending immediately after `open_tab` races shell startup — bytes
        written before the first prompt get eaten by the shell's line
        editor. Waiting until the viewport is non-empty (a prompt has
        been drawn) makes content tests deterministic without a sleep.
        """
        self._wait(lambda: self._safe_dump_text(tab_id).strip() != "",
                   ready_timeout, f"tab {tab_id} shell prompt")
        self.send(tab_id, command + "\n")

    def dump(self, tab_id: int, scrollback: int = 0) -> dict:
        """Terminal viewport as text: {cols, rows, cursor?, rows_text},
        plus `scrollback_rows`, `bracketed_paste` (whether the tab's
        program has DECSET 2004 on) and — when `scrollback` asks for any —
        `scrollback_text`, the history immediately above `rows_text[0]`.

        The key is omitted at 0 so an unset request is byte-identical to
        what every pre-053 client puts on the wire, which is what a
        strict params struct on an older server requires."""
        params: dict = {"tab_id": str(tab_id)}
        if scrollback:
            params["scrollback"] = scrollback
        return self.call("tab.dump", params)

    def dump_text(self, tab_id: int) -> str:
        return "\n".join(self.dump(tab_id)["rows_text"])

    def screenshot(self, scale: int = 1) -> tuple[bytes, int, int]:
        r = self.call("app.screenshot", {"scale": scale})
        return base64.b64decode(r["png"]), r["width"], r["height"]

    def window_metrics(self) -> dict:
        """Window/sidebar logical points plus optional ``terminal_top``.

        Iced reports the exact application-owned terminal origin so pointer and
        screenshot tests follow live product geometry instead of a copied band
        constant. Native adapters may omit it.
        """
        return self.call("app.window_metrics", {})

    def terminal_top(self, metrics: dict | None = None) -> float:
        """Return a trustworthy application-owned terminal Y origin.

        Iced geometry-sensitive tests deliberately fail when the adapter omits
        or corrupts this value; silently falling back to a copied chrome height
        would let the product and test drift together unnoticed.
        """
        value = (metrics or self.window_metrics()).get("terminal_top")
        if isinstance(value, bool) or not isinstance(value, (int, float)):
            raise AssertionError(f"window_metrics has no terminal_top: {value!r}")
        value = float(value)
        if not math.isfinite(value) or value <= 0:
            raise AssertionError(f"window_metrics terminal_top is invalid: {value!r}")
        return value

    def window_resize(self, width: float, height: float) -> None:
        """Test-mode only — set the window's logical size."""
        self.call("window.resize", {"width": float(width), "height": float(height)})

    def sidebar_set_width(self, width: float) -> None:
        """Test-mode only — set the sidebar's logical width. The UI
        clamps to [160, 400] through the workspace, so an out-of-band
        width succeeds at the nearest bound; read the applied value
        back with window_metrics()."""
        self.call("sidebar.set_width", {"width": float(width)})

    def sidebar_set_agents_fraction(self, fraction: float) -> None:
        """Test-mode only, iced only — set the Agents panel's share of the
        sidebar below its divider. The UI clamps to [0.15, 0.85] through
        the workspace; read it back as sidebar_dump()'s
        agent_panel.fraction_permille."""
        self.call("sidebar.set_agents_fraction", {"fraction": float(fraction)})

    def sidebar_dump(self) -> dict:
        """{agents_visible, projects: [{project_id, agents: [{tab_id,
        name, lifecycle, status_text, time_text, is_active}]}],
        hosts?: [{id, label, state, projects: [{key, name, tabs:
        [{key, title}]}]}], sections?: [{role, label, state, dot,
        saved_id?, reconnect_row, fidelity?}]}. The sidebar's
        *last-rendered* agent rows, read from the same per-project cache
        the sidebar paints from — a missed refresh is observable here
        rather than invisible. Ungated, read-only (plan 007 §3.8).

        `hosts` is the host sections in sidebar order, refreshed before
        the read and reporting the mirror's *authoritative* order rather
        than a drag preview (plan 044 §3.1 d7). It is omitted entirely
        when there are none — the Swift Mac app never emits it — so read
        it with `.get("hosts", [])`. Each `key` is the host-qualified
        spelling the UI socket's reorder/focus ops take, so a caller
        needs no incarnation probe.

        `sections` is the *band strip* — every header the sidebar draws
        including the local one, in order (plan 063 §D2). `role` is
        `local` (the in-process band), `session` (the local band under
        `local-backend = session`: the slot's own band, or a placeholder
        while no slot is saved), or `host`. A band is paired to a saved
        host by `saved_id`, never by index — under `session` the leading
        band is itself a host. Omitted when the sidebar draws its classic
        single sticky `PROJECTS` header instead of a strip (in-process
        with no saved hosts, and every Swift reply), so read it with
        `.get("sections", [])`.

        `agent_panel` is iced's Agents panel (plan 080): {visible, sort,
        fraction_permille, entries: [{kind: "group", label, count} |
        {kind: "agent", tab, name, agent, lifecycle, location_text,
        status_text, time_text, is_active, dimmed}]}, every host's agents
        in the panel's order, text in full. The Swift app omits it."""
        return self.call("app.sidebar_dump", {})

    def sidebar_hosts(self) -> list[dict]:
        """`sidebar_dump()["hosts"]`, absent-tolerant."""
        return self.sidebar_dump().get("hosts", [])

    def sidebar_host(self, saved_id: str) -> dict | None:
        return next((h for h in self.sidebar_hosts() if h["id"] == saved_id), None)

    def sidebar_sections(self) -> list[dict]:
        """`sidebar_dump()["sections"]`, absent-tolerant."""
        return self.sidebar_dump().get("sections", [])

    def sidebar_local_band(self) -> dict | None:
        """The sidebar's leading band — the in-process one under
        `in-process`, the slot's under `session`. `None` when the
        sidebar draws no strip at all."""
        return next(
            (s for s in self.sidebar_sections() if s["role"] != "host"),
            None,
        )

    # -- what the window is telling the user ------------------------------
    def notice_dump(self) -> dict:
        """{generation, terminal: {kind, subject, severity, placement,
        message, detail, actions: [{id, label, primary}]} | None,
        bottom_line: {text, severity, source} | None} — the rendered
        strings, ungated (plan 072 §D7b).

        `bottom_line` with `source: "status"` is a five-second toast
        (fifteen for Roost's one-time agent notice):
        read it right after the action that raised it, never after a
        wait. `generation` is what `notice_answer` must echo back."""
        return self.call("app.notice_dump", {})

    def notice_answer(self, kind: str, subject: str, generation: int, action: str) -> None:
        """Test-mode only — press `action` on the terminal notice a
        `notice_dump` returned. Raises `RoostError('not-found')` unless
        that very showing (kind, subject *and* generation) is still on
        screen and still offers the action."""
        self.call(
            "app.notice_answer",
            {"kind": kind, "subject": subject, "generation": generation, "action": action},
        )

    # -- the keyboard (test mode) ------------------------------------------
    def key_event(self, key: str, modifiers=(), text: str | None = None) -> None:
        """Test-mode only — press and release `key` in the window, through
        the handler a real keystroke reaches: shortcuts first, then
        whatever owns the keyboard. `key` is one character or a named key
        (`"Enter"`, `"Escape"`, `"ArrowUp"`, …); `modifiers` any of
        `shift`, `ctrl`, `alt`, `super`. Iced-only; the Swift app answers
        `unknown-op`."""
        params: dict = {"key": key, "modifiers": list(modifiers)}
        if text is not None:
            params["text"] = text
        self.call("app.key_event", params)

    def type_text(self, text: str) -> None:
        """[`key_event`] once per character of `text`, unmodified."""
        for char in text:
            self.key_event(char)

    # -- a row's right-click menu (test mode) ------------------------------
    def context_menu_dump(self, target: dict) -> list[dict]:
        """Test-mode only — the menu `target` would show now:
        `[{action, label, enabled} | {separator: True} | {header: text}]`
        — only an item has a `label`, so filter on `"action" in entry`
        before reading one. `target` is
        `{"tab_id": ref}`, `{"project_id": ref}` or `{"host": saved_id}`;
        a ref is a bare id or the `h<host>.<id>` spelling. Iced-only."""
        return self.call("app.context_menu_dump", {"target": target})["entries"]

    def context_menu_activate(self, target: dict, action: str) -> None:
        """Test-mode only — run one item of that menu through the
        dispatcher a click reaches. Returns once it is dispatched, so wait
        on its effect. A gone row, a stale connection, an item not on the
        menu or disabled, and an open modal are `RoostError('invalid-param')`."""
        self.call("app.context_menu_activate", {"target": target, "action": action})

    def context_menu_open(self, target: dict) -> None:
        """Test-mode only — show that menu on screen, where it owns the
        keyboard until `Enter` runs an item or `Escape` closes it. On
        macOS, whose menu is the native popup, `RoostError('not-supported')`."""
        self.call("app.context_menu_open", {"target": target})

    # -- a banner click's window raise (test mode) -------------------------
    def notification_activate(self, tab: int | str, token: str | None = None) -> None:
        """Test-mode only — click `tab`'s desktop banner, carrying `token`
        as the notification server's activation token would (omit it for a
        server that sends none). Returns once the click is queued, so wait
        on its effect. Iced-only."""
        self.call("app.notification_activate", {"tab_id": str(tab), "token": token})

    def last_activation(self) -> dict:
        """Test-mode only — what the last banner click's raise came to:
        `{outcome, token, activation_global}`, every field `None` until one
        has settled. Iced-only."""
        return self.call("app.last_activation")

    # -- host sessions ----------------------------------------------------
    def host_status(self, id: str | None = None) -> dict:
        """Every saved host's live connection state, or just `id`'s.

        Returns the op's result verbatim: ``{"hosts": [{id, label,
        target, last_connected?, generation, state, reason?, detail?,
        rollup?, retry?}, ...]}``. This is the surface a test asserts
        host state through — never the UI's log, whose lines are an
        operator convenience a refactor is free to reword.

        `generation` counts attempts *started*, so it is the edge to
        wait on when two consecutive attempts fail identically. An
        unknown `id` raises `RoostError('not-found')`, and every
        optional field is absent rather than null."""
        params = {} if id is None else {"id": id}
        return self.call("host.status", params)

    # -- command palette --------------------------------------------------
    # Each op returns the resulting palette state:
    #   {open: bool, frame?: str, query: str, selection: int,
    #    items: [{id, title, subtitle?}]}
    # Activating a row dispatches the same command its keybind would, so
    # these drive command dispatch, not just the overlay.
    def palette_open(self, kind: str = "commands") -> dict:
        return self.call("palette.open", {"kind": kind})

    def palette_state(self) -> dict:
        return self.call("palette.state")

    def palette_query(self, query: str) -> dict:
        return self.call("palette.query", {"query": query})

    def palette_activate(self, item_id: str) -> dict:
        """Confirm the row with `item_id`. Raises RoostError('not-found')
        if no palette is open or no visible row matches."""
        return self.call("palette.activate", {"id": item_id})

    def palette_dismiss(self) -> dict:
        return self.call("palette.dismiss")

    def palette_present(self, items: list[dict], title: str = "", placeholder: str = "") -> dict:
        """Present a caller-supplied list and BLOCK until the user picks a
        row or dismisses. Returns ``{"selected_id"?, "dismissed"}``. Because
        it blocks, drive the selection from a *second* connection (or a
        thread) — see test_provider.py."""
        return self.call(
            "palette.present", {"title": title, "placeholder": placeholder, "items": items}
        )

    # -- agent palette (plan 005) ------------------------------------------
    # Rows carry an optional `agent` payload (absent on every non-agent
    # row): {effective_lifecycle, project, name, status_text, time_text,
    # metrics_text?}. `metrics_text` is omitted while a git-metrics probe
    # is still pending and always present once resolved.

    def palette_items(self, kind: str = "agents") -> list[dict]:
        """Snapshot a palette frame's rows by (re)opening it fresh.

        A frame fixes its row set at push time and `show_*_palette`
        no-ops while a palette is already open (every picker's shared
        semantics), so reading the *current* population means dismissing
        first — mirrors `test_notifications.py`'s `_inbox_ids` helper.
        Leaves the palette closed."""
        self.palette_dismiss()
        st = self.palette_open(kind=kind)
        items = st.get("items", [])
        self.palette_dismiss()
        return items

    def palette_row(self, kind: str, row_id: str) -> dict | None:
        """One row from `palette_items(kind)`, or None if absent."""
        return next((it for it in self.palette_items(kind) if it["id"] == row_id), None)

    def wait_palette_row_field(
        self, kind: str, row_id: str, field: str, expected: object, timeout: float = 5.0
    ) -> dict:
        """Poll (dismiss + reopen) `kind`'s frame until row `row_id`'s
        `field` equals `expected`, then return that row. `field` names a
        top-level item key (`"title"`) or an `agent.<key>` path into the
        agent payload (`"agent.status_text"`).

        This re-push-per-poll form is for state that only changes what a
        *fresh* open would build (e.g. a shell-driven OSC mark moving the
        effective lifecycle). To assert the live-refresh behavior of a
        palette session that must stay open across the wait, poll
        `palette_state()` directly instead — dismissing here would defeat
        that test. Raises `client.Timeout` on overrun."""
        box: dict = {"row": None}

        def pred() -> bool:
            row = self.palette_row(kind, row_id)
            box["row"] = row
            if row is None:
                return False
            value: object = row
            for part in field.split("."):
                if not isinstance(value, dict):
                    return False
                value = value.get(part)
            return value == expected

        self._wait(pred, timeout, f"palette[{kind!r}] row {row_id!r} {field} == {expected!r}")
        return box["row"]

    # -- selection + clipboard (test ops) --------------------------------
    # Mirror the user-driven drag flow (`selection.set` ~ mouseDown +
    # drag), reading back via `selection.dump`. The host clipboard is
    # accessible via `clipboard.dump` ("system" = ⌘V target / CLIPBOARD;
    # "selection" = the per-app selection pasteboard on Mac / PRIMARY on
    # Linux). `clipboard.write` seeds a known value for tests that need
    # to assert paste behavior.

    def selection_set(
        self,
        tab_id: int,
        anchor: tuple[int, int],
        cursor: tuple[int, int],
    ) -> None:
        """Anchor a selection at viewport (col, row) `anchor` and extend
        to viewport (col, row) `cursor`. Raises `RoostError('not-found')`
        if the tab has no live terminal."""
        self.call("selection.set", {
            "tab_id": str(tab_id),
            "anchor": {"col": anchor[0], "row": anchor[1]},
            "cursor": {"col": cursor[0], "row": cursor[1]},
        })

    def selection_clear(self, tab_id: int) -> None:
        self.call("selection.clear", {"tab_id": str(tab_id)})

    def selection_dump(self, tab_id: int) -> dict:
        """Return `{text: str|None, anchor_visible: bool, cursor_visible: bool}`."""
        return self.call("selection.dump", {"tab_id": str(tab_id)})

    def clipboard_dump(self, target: str = "system") -> str | None:
        return self.call("clipboard.dump", {"target": target}).get("text")

    def clipboard_write(self, target: str, text: str) -> None:
        self.call("clipboard.write", {"target": target, "text": text})

    def clipboard_write_image(self, png: bytes) -> None:
        """Put a real PNG on the SYSTEM clipboard (plan 047 §3.5).

        The seam the host image-paste lane needs: an IPC-only harness
        has no other way to put an image where a paste will find it.
        `text` and `image_png` are exclusive, and only `system` makes
        sense for an image — PRIMARY carries text and the paste path
        never probes it, so `selection` is `invalid-param`.

        Returns once the image can be read back off the platform
        clipboard, so a paste issued straight afterwards reads what this
        put there.

        Refusals, all `RoostError`: `not-supported` when the UI was
        launched without ROOST_TEST_MODE=1, or when the display server
        refused the write and it is a Wayland session (a compositor with
        no data-control clipboard to offer, issue #302) — a lane's cue
        to skip; `invalid-param` for bytes that do not decode as an
        8-bit RGBA-reducible PNG or that exceed the 40 MP pixel cap.
        iced only — the Mac handler has no name for the field and
        answers `unknown-field`."""
        self.call("clipboard.write", {
            "target": "system",
            "image_png": base64.b64encode(png).decode("ascii"),
        })

    def clipboard_write_files(self, paths) -> None:
        """Put copied files on the SYSTEM clipboard, the way a file
        manager's copy leaves them (plan 073 D2): on macOS one item per
        file with its URL and, as text, only its name, as Finder does; on
        Linux `text/uri-list`. A paste then finds the files.

        Every path must be **absolute**. Linux canonicalizes each path and
        drops one that does not exist, so pass real files and compare
        against their canonical paths. An empty list writes nothing and
        leaves the clipboard as it was. Returns once a paste could read
        the files.

        Refusals, all `RoostError`: `not-enabled` without ROOST_TEST_MODE=1
        at UI launch; `not-supported` when a Wayland session refused the
        write; `invalid-param` for a relative path. iced only — the Swift
        app answers `unknown-op`."""
        self.call("clipboard.write_files", {"paths": [str(path) for path in paths]})

    # -- files into a tab (plan 047 §3.4) ---------------------------------
    def tab_send_file(self, tab: str | int, paths) -> dict:
        """Send local files to a tab — the drop route, as an op.

        `tab` takes `tab.focus`'s spelling: a bare id (or an int) for a
        local tab, `h<host>.<id>` for a connected host's. Every path
        must be **absolute**; duplicates are dropped first-seen.

        Returns the result verbatim: ``{"pasted": str, "uploads":
        [{source, name, path, bytes}, ...], "skipped": [{path,
        reason}, ...]}`` — `uploads` empty and `pasted` the escaped
        local paths for a local tab.

        **Blocks** until the paste has been queued in the tab (what
        `tab_capture_pty_input` sees), not until the host acknowledges
        anything — the data plane has no acknowledgement. A large
        upload can therefore take a while; the client's own socket
        timeout, if one was set, is what bounds the wait.

        Every refusal raises `RoostError` with the op's code:
        `not-found` for a tab this UI does not have, `host-unavailable`
        for a host that is frozen, gone or reconnected mid-gesture,
        `invalid-param` for a relative path or a batch where every item
        was skipped, `too-large` / `store-full` from the host."""
        return self.call(
            "tab.send_file",
            {"tab": str(tab), "paths": [str(path) for path in paths]},
        )

    # -- test-only PTY drain ops (ROOST_TEST_MODE=1) ---------------------
    # `tab.feed_pty_bytes` injects bytes into a tab's PTY-output drain;
    # `tab.capture_pty_input` reads the bytes the UI has queued back
    # onto the PTY input channel (keystrokes, paste, OSC reply replies).
    # Both require ROOST_TEST_MODE=1 at UI launch — without it the
    # server returns `not-enabled` (RoostError, code "not-enabled").
    # The companion `tab.dump_resolved` is ungated (richer read of the
    # same render state `tab.dump` exposes).
    #
    # Together these let the harness exercise OSC drains, reply
    # round-trips, and other byte-level wiring end-to-end — the
    # missing rung between Rust/Swift unit tests and the user-driven
    # IO injectors under `tools/input/`. See
    # `docs/development/test-automation.md` ("Test-mode IPC ops") for
    # the full rationale.

    def tab_feed_pty_bytes(self, tab_id: int, data: bytes) -> None:
        """Inject raw bytes into a tab's PTY-output drain as if the
        supervisor had emitted them. Indistinguishable from real PTY
        output to the OSC scanner + libghostty. Raises
        `RoostError('not-enabled')` when ROOST_TEST_MODE=1 was not set
        at UI launch; `RoostError('not-found')` for unknown tab id."""
        self.call("tab.feed_pty_bytes", {
            "tab_id": str(tab_id),
            "data": base64.b64encode(data).decode("ascii"),
        })

    def tab_feed_ime(
        self,
        tab: int,
        action: str,
        text: str = "",
        cursor: tuple[int, int] | None = None,
    ) -> None:
        """Drive an IME preedit/commit/session-boundary event through
        the UI's active keyboard route — the same production path
        (`ime_preedit` / `ime_commit` / `ime_session_boundary`) a real
        input method takes. `action` in {"preedit", "commit",
        "clear"}. Routes by keyboard route, not directly by `tab`:
        `tab` must match the tab currently holding the route or the
        call raises `RoostError('invalid-param')` rather than
        silently feeding the wrong tab. `cursor`, if given, is a
        `(start, end)` byte-offset pair into `text` for the preedit
        cursor/underline span; both ends are required together.
        Gated by ROOST_TEST_MODE=1 (raises `RoostError('not-enabled')`
        when off); iced-only for now — Mac has no IME test-mode op."""
        params: dict = {
            "tab_id": str(tab),
            "action": action,
            "text": text,
        }
        if cursor is not None:
            params["cursor_start"] = cursor[0]
            params["cursor_end"] = cursor[1]
        self.call("tab.feed_ime", params)

    def tab_capture_pty_input(self, tab_id: int, drain: bool = True) -> bytes:
        """Return (and by default drain) the bytes the UI has queued
        onto this tab's PTY-input channel since the last drain.
        `drain=True` is the typical test pattern: feed → capture →
        assert; the second call will return empty. Same gating +
        error shape as `tab_feed_pty_bytes`."""
        res = self.call("tab.capture_pty_input", {
            "tab_id": str(tab_id),
            "drain": drain,
        })
        return base64.b64decode(res.get("data", "") or "")

    def tab_dump_resolved(self, tab_id: int) -> dict:
        """Snapshot the live viewport AFTER the production color
        resolver has run (including the theme's bold-color override).
        Returns `{cols, rows, cells: [{row, col, text, fg, bg,
        has_explicit_bg, bold, italic, inverse}, ...]}` with fg/bg as
        `#RRGGBB` hex strings, plus `images` (the Kitty placements, in
        draw order) when there are any. Ungated — safe outside test mode."""
        return self.call("tab.dump_resolved", {"tab_id": str(tab_id)})

    def tab_memory_usage(self, tab_id: int | str) -> dict:
        """`tab.memory_usage`: `{tab_id, terminal, mirror?}`, each
        figure libghostty's per-screen memory plus `resident_bytes` /
        `virtual_bytes` totals. `tab_id` may be a host-qualified
        `h<n>.<id>` on a UI socket."""
        return self.call("tab.memory_usage", {"tab_id": str(tab_id)})

    def tab_dispatch_mouse_event(
        self,
        tab_id: int,
        kind: str,
        button: str,
        cell_x: int,
        cell_y: int,
        mods: int = 0,
        overshoot: int = 0,
    ) -> None:
        """Drive a synthetic mouse event into the UI's mouse handler at
        cell-grid coordinates. Same `routeMouseEvent` path the real
        NSEvent / GestureClick takes, so the negotiated mouse-tracking
        mode + encoder format are honored exactly.

        On the Rust UI the whole press handler runs, so `mods` also says
        whether the **link** modifier is held: a left press on a URL
        opens it through the UI's own launcher (plan 063 §D11). The Mac
        UI drives the encoder alone.

        `overshoot` (iced only) puts the pointer that many rows past the
        grid — negative above it, positive below — with `cell_x`/`cell_y`
        the cell it clamps to; a selection drag held there auto-scrolls.
        The key is sent only when non-zero: the params are strict, so an
        older server refuses a request that names it.

        `kind` ∈ {"press","release","motion"}; `button` ∈
        {"left","right","middle","wheel_up","wheel_down","none"}
        (use "none" for motion-no-button events under mode 1003).
        Gated by ROOST_TEST_MODE=1; raises `RoostError('not-enabled')`
        when the gate is off, `not-found` for an unknown tab id."""
        params: dict = {
            "tab_id": str(tab_id),
            "kind": kind,
            "button": button,
            "cell_x": cell_x,
            "cell_y": cell_y,
            "mods": mods,
        }
        if overshoot:
            params["overshoot"] = overshoot
        self.call("tab.dispatch_mouse_event", params)

    def app_set_window_focus(self, focus: bool) -> None:
        """Drive the focus-tracking emit path without taking real OS
        focus. Mode 1004 → `\\x1b[I` / `\\x1b[O` lands on the active
        tab's input channel. Gated by ROOST_TEST_MODE=1."""
        self.call("app.set_window_focus", {"focus": focus})

    def app_cursor_shape(self) -> str:
        """Return the active tab's currently-applied W3C cursor name
        (canonical: empty body and `"default"` both return
        `"default"`). Ungated."""
        res = self.call("app.cursor_shape", {})
        return res.get("shape", "")

    def app_active_terminal_focused(self) -> bool:
        """Return whether the active tab's terminal owns the UI's *logical*
        keyboard route. Toolkit adapters expose this independently of
        compositor/toplevel focus. Ungated (read-only); False when there is
        no live active terminal or another in-app surface owns keyboard input."""
        res = self.call("app.active_terminal_focused", {})
        # Direct key access (not .get with a default): a missing field is
        # a protocol violation that should surface, not silently read as
        # unfocused. The op always sends a JSON bool.
        return bool(res["focused"])

    def app_selected_tab_id(self) -> int:
        """Return the tab id selected in the active project's AdwTabView —
        the on-screen tab (UI truth), independent of the core's active tab.
        Lets tests assert the UI selection and `identify().active_tab_id`
        agree. Ungated (read-only); 0 when there's no selection."""
        res = self.call("app.selected_tab_id", {})
        return int(res["tab_id"])

    def app_dock_badge(self) -> str | None:
        """Return the macOS Dock tile's live badge label, or `None` when
        the badge is cleared. Read straight off AppKit — the UI does not
        re-derive it from its notification inbox first, so this asserts
        the badge write actually landed.

        Gated by ROOST_TEST_MODE=1 (raises `RoostError('not-enabled')`
        when off) and macOS-iced-only: the iced UI on Linux answers
        `RoostError('not-implemented')`; the Swift Mac app has no
        dispatcher case at all and answers `RoostError('unknown-op')`
        (same as `tab.feed_ime`)."""
        res = self.call("app.dock_badge", {})
        # Direct key access: a missing field is a protocol violation, and
        # `.get` would read it as "badge cleared" — the exact state the
        # badge tests wait for.
        return res["label"]

    def app_menu_dump(self) -> list[dict]:
        """Read back the macOS iced UI's live native menu bar — walks the
        actual `NSApp.mainMenu`, not a re-derivation from the keybind
        table. Returns the `menus` list: `[{"title", "items": [{"title",
        "key_equivalent", "modifiers", "enabled", "state", "separator",
        "action"}, ...]}, ...]`.

        Gated by ROOST_TEST_MODE=1 (raises `RoostError('not-enabled')`
        when off) and macOS-iced-only, same as `app_dock_badge`."""
        res = self.call("app.menu_dump", {})
        return res["menus"]

    def app_menu_activate(self, path: list[str]) -> None:
        """Resolve `path` (a title path, e.g. `["File", "New Tab"]`,
        real U+2026 ellipses — never `...`) through the live native menu
        bar and fire it via `performActionForItemAtIndex:`, the same
        dispatch a real click takes.

        Raises `RoostError('invalid-param')` for an unknown path, an
        ambiguous one (two items sharing a title at the same level), or
        a disabled item. The fired event lands on a later update turn —
        callers must condition-wait on the observable effect, never
        assert synchronously on this call returning. Gated by
        ROOST_TEST_MODE=1, macOS-iced-only, same as `app_dock_badge`."""
        self.call("app.menu_activate", {"path": path})

    def app_update_status(self) -> dict:
        """Read back the macOS iced UI's Sparkle updater state:
        `{"framework_loaded": bool, "updater": "started"|"unavailable",
        "reason": str|None, "check_id": int, "last_check": None |
        {"outcome": "found"|"none"|"error", "version": str|None,
        "detail": str|None}}`.

        `check_id` increments once per completed check, so callers
        condition-wait on it advancing rather than on `last_check`
        becoming non-null — otherwise a poll can pass on the previous
        check's result. Gated by ROOST_TEST_MODE=1, macOS-iced-only,
        same as `app_dock_badge`."""
        return self.call("app.update_status", {})

    def app_update_check(self) -> None:
        """Start a non-interactive Sparkle check
        (`checkForUpdateInformation` — no UI, no download). Returns as
        soon as the check is dispatched; the result lands in
        `app_update_status` via the updater delegate, so callers
        condition-wait on `check_id` advancing.

        Raises `RoostError('internal')` when the updater is unavailable
        (no framework beside the executable, or it refused to start).
        Gated by ROOST_TEST_MODE=1, macOS-iced-only, same as
        `app_dock_badge`."""
        self.call("app.update_check", {})

    def app_notification_status(self) -> dict:
        """Read back the macOS iced UI's `UNUserNotificationCenter`
        backend state: `{"backend": "available"|"unavailable", "reason":
        str|None, "authorized": bool}`.

        `backend` is `"available"` once the UN delegate installed (a
        bundled launch that reached its first window), `"unavailable"`
        for every bare-binary build and a bundled app before its first
        window. `authorized` is always `False` in this suite — CI's TCC
        authorization state is unknowable, so nothing here asserts it
        `True`. Gated by ROOST_TEST_MODE=1, macOS-iced-only, same as
        `app_dock_badge`."""
        return self.call("app.notification_status", {})

    def app_secure_input(self) -> dict:
        """Read Secure Keyboard Entry as the UI's owner holds it:
        `{"desired", "owned", "indicator", "manual", "auto",
        "app_active", "password_input"}`, all bools.

        `desired` is `app_active and (manual or (auto and
        password_input))`; assert that formula against the reported
        inputs rather than an outcome, since a bare binary may never be
        the active app. Gated by ROOST_TEST_MODE=1; the iced UI answers on
        every OS (all `False` off macOS), the Swift app `unknown-op`."""
        return self.call("app.secure_input", {})

    def tab_expand_selection_at(
        self,
        tab_id: int,
        col: int,
        row: int,
        click_count: int,
    ) -> dict:
        """Drive the production double-/triple-click word/line
        expansion at `(col, row)` and commit the resulting span as the
        tab's selection. `click_count` must be >= 2 (the wire layer
        rejects anything smaller with `invalid-param`).

        Returns `{col0, col1, text}` mirroring the wire result. Both
        col fields are inclusive cell indices; `text` is the selected
        substring or `None` for a single-cell span that the renderer
        reports as empty. Gated like `tab.feed_pty_bytes`."""
        return self.call("tab.expand_selection_at", {
            "tab_id": str(tab_id),
            "col": col,
            "row": row,
            "click_count": click_count,
        })

    @staticmethod
    def palette_item_ids(state: dict) -> list[str]:
        return [it["id"] for it in state.get("items", [])]

    # -- waits (poll the op set; no sleeps in tests) ----------------------
    def wait_state(self, tab_id: int, state: str, timeout: float = 5.0) -> None:
        self._wait(lambda: (self.tab(tab_id) or {}).get("state") == state,
                   timeout, f"tab {tab_id} state == {state!r}")

    def wait_lifecycle(self, tab_id: int, lifecycle: str, timeout: float = 5.0) -> None:
        self._wait(lambda: self.agent_lifecycle(tab_id) == lifecycle,
                   timeout, f"tab {tab_id} agent_lifecycle == {lifecycle!r}")

    def wait_shell_state(self, tab_id: int, shell_state: str, timeout: float = 5.0) -> None:
        self._wait(lambda: self.shell_state(tab_id) == shell_state,
                   timeout, f"tab {tab_id} shell_state == {shell_state!r}")

    def wait_notification(self, tab_id: int, pending: bool, timeout: float = 5.0) -> None:
        self._wait(lambda: self.has_notification(tab_id) is pending,
                   timeout, f"tab {tab_id} has_notification == {pending}")

    def wait_password_input(self, tab_id: int, at_prompt: bool, timeout: float = 5.0) -> None:
        self._wait(lambda: self.password_input(tab_id) is at_prompt,
                   timeout, f"tab {tab_id} password_input == {at_prompt}")

    def wait_text(self, tab_id: int, needle: str, timeout: float = 5.0) -> None:
        self._wait(lambda: needle in self._safe_dump_text(tab_id),
                   timeout, f"tab {tab_id} viewport contains {needle!r}")

    def wait_gone(self, tab_id: int, timeout: float = 5.0) -> None:
        self._wait(lambda: self.tab(tab_id) is None, timeout, f"tab {tab_id} closed")

    def _safe_dump_text(self, tab_id: int) -> str:
        try:
            return self.dump_text(tab_id)
        except RoostError as e:
            if e.code == "not-found":  # tab not live yet / closed mid-poll
                return ""
            raise

    @staticmethod
    def _wait(pred, timeout: float, what: str, interval: float = 0.1) -> None:
        # Every wait_*/run helper funnels through here, so scaling the
        # budget once covers them all (see scaled_timeout / ROOST_TEST_TIMEOUT_SCALE).
        eff = scaled_timeout(timeout)
        deadline = time.monotonic() + eff
        while True:
            if pred():
                return
            if time.monotonic() >= deadline:
                raise Timeout(f"timed out after {eff}s waiting for {what}")
            time.sleep(interval)
