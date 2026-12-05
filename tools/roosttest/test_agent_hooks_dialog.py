"""The Agent Integration card, end to end — plan 064 §7 W5, reshaped by
DL-36 and DL-38.

One card: `Agent Integration…` in the command palette opens it, with a
switch per agent Roost connects. There is no first-run card — every agent
connects without touching its config, so there is nothing to ask before
the user does. Driven through `app.dialog_dump` / `app.dialog_answer`,
which is `tools/roosttest/`'s only view of a modal — see
`docs/reference/ipc.md` for the shapes.

Every case here launches its **own** jailed Roost (`agent_jail.py`),
never the harness's shared session UI: confirming the card writes this
machine's `config.conf`, and a launch runs the agent retire, which can
rewrite agent files. The jailed launch is the one place in the tree that
lifts the install engine's test-mode refusal (`ROOST_AGENT_HOOKS_FORCE=1`),
and everything it can reach is inside the jail. `Jail.assert_jailed` runs
on the merged environment immediately before every spawn.
"""

from __future__ import annotations

from agent_jail import (
    CONNECTED_AGENTS,
    INSTALLABLE_AGENTS,
    Jail,
    jailed_socket,
    jailed_ui,
    wait_for_jailed_window,
    wait_for_log_line,
)
from client import Roost, scaled_timeout


# ---------------------------------------------------------------------------
# Driving one jailed UI
# ---------------------------------------------------------------------------


def client(jail: Jail) -> Roost:
    return Roost(str(jailed_socket(jail)), timeout=scaled_timeout(30))


def dump(roost: Roost) -> dict:
    return roost.call("app.dialog_dump", {})


def answer(roost: Roost, action: str) -> dict:
    return roost.call("app.dialog_answer", {"action": action})


def wait_for_card(roost: Roost) -> dict:
    """Block until the card is up, and return its dump.

    A condition wait rather than a settle: the card is raised from the
    engine feed, one status walk after the palette row was activated."""
    seen: list[dict] = []

    def carded() -> bool:
        card = dump(roost)
        if card.get("dialog") != "agent_hooks":
            return False
        seen.append(card)
        return True

    Roost._wait(carded, 30.0, "the agent-hooks card to open")
    card = seen[0]
    assert card["mode"] == "preferences", card
    return card


def assert_no_card(roost: Roost) -> None:
    card = dump(roost)
    assert card.get("dialog") is None, f"a dialog was raised: {card}"


def assert_untouched(jail: Jail) -> None:
    """Nothing was written: no key, no state record, no agent file.

    Read after the jailed process has exited (`jailed_ui`'s teardown
    waits for it), so an absence is an absence rather than a race."""
    assert jail.read_key() is None, "agent-hooks was written"
    assert jail.read_integration() is None, "agent-integration was written"
    jail.assert_no_agent_file()


def open_card(roost: Roost) -> dict:
    """`Agent Integration…` through the command palette, the way a user
    reaches it — the action is default-unbound, so the palette row is the
    one surface it has."""
    roost.palette_dismiss()
    roost.palette_open()
    roost.palette_activate("agent_hooks")
    roost.palette_dismiss()
    return wait_for_card(roost)


# ---------------------------------------------------------------------------
# A launch asks nothing
# ---------------------------------------------------------------------------


def test_a_launch_raises_no_card_and_writes_nothing(short_root):
    """Every agent installed and no key answered — the state the old
    first-run card asked about — and a launch raises nothing, even
    across a focus cycle, and writes nothing.

    The retire's log line is the wait: it is started from the same
    `window_opened` that once raised the card, and it reports from the
    engine feed, so by the time it is logged a card would be up."""
    jail = Jail(short_root, present=INSTALLABLE_AGENTS)

    with jailed_ui(jail) as (proc, log):
        wait_for_jailed_window(jail, proc, log)
        wait_for_log_line(log, "agent retire finished", "the jailed UI's retire to report")
        with client(jail) as roost:
            assert_no_card(roost)
            roost.app_set_window_focus(focus=False)
            roost.app_set_window_focus(focus=True)
            assert_no_card(roost)

    assert_untouched(jail)


def test_the_test_mode_fence_writes_nothing(short_root):
    """`ROOST_TEST_MODE=1` without `ROOST_AGENT_HOOKS_FORCE=1` writes
    nothing: the retire is refused, and the card's Apply is refused too.

    This is the fence that protects every other lane in the whole suite:
    the harness's own UI runs under `ROOST_TEST_MODE` against the
    developer's real `$HOME`. Asserted inside the jail, so proving it
    costs nothing."""
    jail = Jail(short_root, present=INSTALLABLE_AGENTS)

    with jailed_ui(jail, force=False) as (proc, log):
        wait_for_jailed_window(jail, proc, log)
        with client(jail) as roost:
            assert_no_card(roost)
            open_card(roost)
            answer(roost, "toggle:claude")
            # Refused on the main thread inside this call, before anything
            # is queued (`App::agent_set_hooks_op`), so there is no write
            # left to race once it returns.
            answer(roost, "confirm")
            assert_no_card(roost)

    assert_untouched(jail)


# ---------------------------------------------------------------------------
# The card
# ---------------------------------------------------------------------------


def test_the_card_reads_the_switches_off_disk(short_root):
    """Opening the card re-reads the switches **from disk**, not from
    the snapshot this process launched with, and says how each agent is
    connected. Cursor is retired (DL-38) and has no row.

    This process is not the keys' only writer — `roostctl agent set
    --local` writes them with no UI running — so a card built from the
    launch-time value would show switches that disagree with the file it
    is about to overwrite. The key is changed underneath a *running* UI
    here, which is the only way to tell the two apart.

    Cancel is Esc's route (`App::agent_hooks_key` maps both to the same
    dismiss), and it writes nothing."""
    jail = Jail(short_root, present=("claude", "codex", "cursor"))

    with jailed_ui(jail) as (proc, log):
        wait_for_jailed_window(jail, proc, log)
        with client(jail) as roost:
            # Somebody else switches Claude off while this UI runs.
            jail.config.write_text("agent-integration = -claude\n")

            card = open_card(roost)
            assert card["title"] == "Agent integration"
            assert card["buttons"] == ["Cancel", "Apply"], card
            rows = {row["agent"]: row for row in card["rows"]}
            assert list(rows) == list(CONNECTED_AGENTS), rows
            assert {agent: row["delivery"] for agent, row in rows.items()} == {
                "claude": "env",
                "codex": "7501",
                "grok": "7501",
                "opencode": "env",
            }, rows
            assert rows["claude"]["on"] is False, (
                "the card read its launch-time snapshot, not the key on disk"
            )
            assert rows["claude"]["status"] == "Off", rows["claude"]
            assert rows["codex"]["on"] is True, rows["codex"]
            assert rows["codex"]["status"] == "Built in", rows["codex"]
            assert rows["grok"]["status"] == "not found", rows["grok"]
            assert all(not row["files"] for row in rows.values()), rows

            answer(roost, "cancel")
            assert_no_card(roost)

    assert jail.read_integration() == "-claude", "cancel rewrote the switches"
    jail.assert_no_agent_file()


def test_a_survey_does_not_steal_the_screen_from_another_dialog(short_root):
    """A survey finishes in the background. If the user has opened
    something else in the meantime it stands down — a card that appears
    over a question somebody is already answering takes the screen away
    from them, and the card is one palette row away."""
    jail = Jail(short_root, present=("claude",))

    with jailed_ui(jail) as (proc, log):
        wait_for_jailed_window(jail, proc, log)
        with client(jail) as roost:
            # Any other member of the `HostDialog` family will do; the
            # local-backend switch is the one reachable from a palette
            # row with no host set up.
            roost.palette_dismiss()
            roost.palette_open()
            roost.palette_activate("local:use_session")
            roost.palette_dismiss()
            assert dump(roost).get("dialog") == "confirm_switch", dump(roost)

            # Now ask for the agent-hooks card: its survey completes and
            # finds the screen taken.
            roost.palette_open()
            roost.palette_activate("agent_hooks")
            roost.palette_dismiss()
            wait_for_log_line(
                log,
                "another dialog is open; not raising the agent-hooks card",
                "the survey to stand down",
            )
            assert dump(roost).get("dialog") == "confirm_switch", (
                "the survey replaced a dialog the user was already answering"
            )
            answer(roost, "cancel")


def test_the_card_can_turn_it_all_off_and_writes_no_file(short_root):
    """Every switch off is `off`, not an empty value — an empty value
    parses back as "nobody has answered", which turns every agent back
    on — which is why the button says so rather than reading a bare
    "Apply". Applying writes the two keys and nothing else."""
    jail = Jail(short_root, present=("codex", "grok"))

    with jailed_ui(jail) as (proc, log):
        wait_for_jailed_window(jail, proc, log)
        with client(jail) as roost:
            card = open_card(roost)
            assert all(row["on"] for row in card["rows"]), card
            for agent in CONNECTED_AGENTS:
                answer(roost, f"toggle:{agent}")
            card = dump(roost)
            assert all(not row["on"] for row in card["rows"]), card
            assert card["buttons"] == ["Cancel", "Apply: turn off"], card

            answer(roost, "confirm")
            Roost._wait(
                lambda: jail.read_integration() == "off",
                30.0,
                "the apply to write `agent-integration = off`",
            )
            assert_no_card(roost)

    assert jail.read_key() == "off"
    assert jail.read_integration() == "off"
    jail.assert_no_agent_file()
