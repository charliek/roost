---
name: roost
description: "Drive Roost, the desktop terminal multiplexer for coding agents, through its roostctl CLI. Use only when the user mentions Roost or asks to open, inspect, drive, or wait on Roost tabs or projects, which includes asking to start a worker session in a Roost tab, to run tasks in parallel in Roost tabs, or to orchestrate agents in tabs. Do not use merely because a task could benefit from a background terminal, a second shell, or parallel work. Requires a running Roost: `roostctl identify` must answer."
---

# Roost

Roost is a desktop terminal multiplexer for coding agents: a sidebar of projects, tabs in each project, one terminal per tab. `roostctl` talks to the running Roost over a local socket. Use it to open tabs, send input, read a tab's screen, wait on a tab's state, and notify the user.

If `command -v roostctl` finds nothing, run `"$ROOST_ROOSTCTL"` wherever this skill says `roostctl`; if that is unset too, `roostctl` is not installed where this shell runs (a tab on a remote host, for example).

Before any other command, check that a Roost answers:

```bash
roostctl identify --json
```

If it fails, report the error `code` it printed and stop. `no-target` means no Roost is running or reachable from here. `ambiguous-target` means several Roost UIs are running and the user has to say which one; then pass it as `--target` (`mac`, `linux`, or `iced`) on every command. Do not start Roost, and do not guess socket paths to get around a failure.

Inside a Roost tab, `ROOST_TAB_ID` and `ROOST_SOCKET` are set. `ROOST_TAB_ID` is **your own tab**, the one this agent runs in:

```bash
printf '%s\n' "${ROOST_TAB_ID:-not in a Roost tab}"
```

A verb that takes `--tab` falls back to `ROOST_TAB_ID` when you leave the flag out, so inside Roost an omitted `--tab` means your own tab. Two verbs never read `ROOST_TAB_ID`: `events`, whose `--tab` is only a filter, and `tab send-file`, which exits 2 without an explicit `--tab`.

Leave `--socket` and `--target` out inside a Roost tab. In a tab on the local session, `ROOST_SOCKET` names the session, and without either flag `roostctl` reaches the window that owns it, so `palette`, `screenshot` and `tab focus` work there too. `--socket "$ROOST_SOCKET"` would keep a command on the session instead.

## Learn the current CLI

The installed binary is the authority for command syntax. Start with:

```bash
roostctl --help
```

Then print the help of the group or verb you need:

```bash
roostctl tab --help
roostctl project --help
roostctl open --help
roostctl wait --help
roostctl events --help
roostctl notify --help
roostctl rpc --help
```

Do not bake syntax from memory or from the examples below; read `--help` before a verb's first use. Never probe a verb by running it with only its required flags: `open --project X` and `project ensure --name X` fill in the rest (`--cwd` is `$PWD`) and create the project if none has that name, and `open` also opens a tab.

Every verb accepts `--json`, before or after the verb, and then prints its result as JSON on stdout. A failure goes to stderr as `{"error":{"code","message"}}` under `--json`, and as `roostctl: <code>: <message>` without it. `open`, `project ensure`, `events`, and `rpc` always print JSON. The hook-writing verbs `agent ensure`, `agent set`, `agent install`, and `agent uninstall` differ: when part of their work fails they exit 1 with their report on stdout and no error envelope.

The full reference is <https://charliek.github.io/roost/reference/cli/>.
The automation guide is <https://charliek.github.io/roost/guides/automation/>.

## Understand projects, tabs, and state

- A **project** is a named working directory in the sidebar, and it holds **tabs**. A tab is one terminal running one shell or command. Roost has one window and no splits or panes.
- Every tab has a `state`: `none`, `running`, `needs_input`, or `idle`. A plain shell sets it only through the OSC 133 prompt marks of shell integration, which Roost loads for zsh and bash 4.4 or newer: `running` while a foreground command runs, `none` at its prompt. A shell without the marks stays `none` while work runs (its `shell_state` in `tab list --json` stays `unknown`), so wait on a shell's output text, not its state. An agent whose hooks report to Roost drives the state itself: `running` during its turn, `needs_input` when it waits on the user or its turn failed, `idle` when its turn ended. `roostctl agent status` shows which agents have hooks installed.
- Tab and project ids are integers, written as strings in JSON (`"7"`). A tab on a connected remote host is `h<host>.<id>` (`h2.7`); `--help` says which verbs take that form.
- Ids belong to the running Roost. A restart, or a switch of its local backend, gives every tab a new id, so re-read ids after either.
- `roostctl identify --json` lists `ops`, the operations this Roost serves right now. If `ops` lacks `events.subscribe` and there is no `local_session_socket` (a Roost older than your `roostctl`), `wait`, `events` and `tab prompt` refuse with `unsupported`; tell the user to update Roost. A session's own `identify` carries no `instance_id`; its identity is `session_id`.
- `ops` can also list seams that exist for Roost's own UI and test suite: the `app.*` family, `tab.feed_*`, `tab.capture_pty_input`, and more under `ROOST_TEST_MODE=1`. Never call them.

## Recipes

The recipes run in bash and need `jq`; watching events also needs `timeout` from GNU coreutils, which stock macOS lacks. They use placeholders: `X` is a project name, `N` is a tab id you parsed from JSON output, and `"$PWD"` is the directory to work in. Substitute real values before running a line.

### Open a tab that runs a command

Only do this when the user asked for something to run in Roost. `open` finds the project named `X`, or creates it at `--cwd`, then opens a tab in it running the command after `--`. It prints `{"project","tab","created"}`. Keep that output and check the exit before taking the new tab's id from `.tab.id`, because a plain `jq` also succeeds on the empty output of a failed `open`:

```bash roost-recipe
out=$(roostctl open --project X --cwd "$PWD" --title tests --hold --no-activate --json -- sh -c 'make test; echo "make exited $?"') || exit 1
tab=$(printf '%s' "$out" | jq -er .tab.id) || exit 1
roostctl wait --tab "$tab" --text 'make exited' --timeout 600
roostctl tab dump --tab "$tab" --scrollback 200
```

Without `--hold` the tab closes as soon as the command exits, taking its output with it. With `--hold` an interactive shell takes over afterwards and the output stays on screen. Without a command, the tab opens the default shell.

The command after `--` is run directly, not through the user's interactive shell, so it does not get the `PATH` their shell's startup files add (`~/.local/bin`, a version manager's shims): a bare `claude` or `agy` can fail with `not found`. Add `--shell` to run it through their interactive shell instead, as the next recipe does. The command must still be a program: a shell alias or function is not found, so use the program's own name or path. `--shell` needs a `roostctl` newer than 0.1.0 (`roostctl open --help` lists it); on an older one, put the shell there yourself: `-- "$SHELL" -ic 'exec claude'`.

### Start a coding agent in a tab

Write the agent's task to a file rather than quoting a long prompt on the command line, then open a tab that runs the agent with a one-line prompt pointing at the file. Everything after `--` is the agent's own command line, passed as separate words:

```bash roost-recipe
out=$(roostctl open --project X --cwd "$PWD" --title worker-a --shell --hold --no-activate --json -- claude --name worker-a "Read $PWD/worker-a-task.md and do what it says.") || exit 1
tab=$(printf '%s' "$out" | jq -er .tab.id) || exit 1
roostctl wait --tab "$tab" --state running --state needs_input --state idle --timeout 60 --json
```

The wait confirms the agent started: `running` means it took its prompt, and `idle` that it has already finished its first turn. `needs_input` this early is usually the agent asking whether to trust the folder; read the tab with `tab dump` and leave that decision to the user unless they gave it to you. Keep each tab's id: every later command needs it.

For Claude Code, `--name` titles the session and `--remote-control worker-a` makes it reachable from the user's other devices; give both at launch. To start several agents and coordinate them, follow [Coordinate other agents](#coordinate-other-agents).

### Type a slash command into an agent

A slash command typed into a Claude Code tab runs even while the agent is mid-turn. Send it with its Enter in one write, then wait for the command's own confirmation:

```bash roost-recipe
roostctl tab send --tab N --bytes '/rename worker-a\r'
roostctl wait --tab N --text 'Session renamed' --timeout 10
```

If the wait times out, read the tab. When the command is still sitting in the input box, send Enter on its own (`--bytes '\r'`).

### Send input to a tab and wait

A tab running a shell shows the line you type, and `wait --text` matches anywhere on the tab's current screen, a previous run's output included. So end the command with a marker unique to this run, split by quotes in the typed line so that only the output joins it. `sh -c` keeps the typed syntax the same whichever shell the tab runs, fish included:

```bash roost-recipe
run=$RANDOM$RANDOM
roostctl tab send --tab N --bytes "sh -c 'make test; echo \"make-done-\"$run \$?'\n"
roostctl wait --tab N --text "make-done-$run" --timeout 600
```

`--bytes` decodes escapes: `\r` is Enter (a shell also takes `\n`), `\x1b` is Escape. `--no-timeout` waits for as long as it takes; only use it when the user asked you to wait indefinitely.

### Prompt an agent and wait for its turn

`tab prompt` writes the prompt, then Enter as a separate write, then waits behind an activity gate before waiting for the turn to settle. It is one verb closing the race a `tab send` followed by a separate `wait --state running` can miss:

```bash roost-recipe
roostctl tab prompt --tab N --timeout 600 'Summarize the failing tests in one paragraph.'
roostctl tab prompt --tab N --until running --timeout 30 --file "$PWD/answer.md"
```

`--timeout` is required unless you pass `--no-timeout`: a turn's length is not something this verb can guess. `--until running` returns as soon as the turn starts instead of when it ends. `--file` reads the prompt from a file (`-` is stdin), which is the way to send an agent anything longer than a line; a prompt is at most 32 KiB, so put a longer document in a file and name it in the prompt. A prompt with a line break goes in as one paste when the tab's program has bracketed paste on (`tab dump --json` shows `bracketed_paste`; Claude Code and Antigravity CLI turn it on). It goes in raw when the mode is off, or when the Roost serving the tab is older than that field: then it arrives as one message only where the program takes a line feed as a new line, and a program that takes it as Enter, or a shell, submits or runs it line by line. `tab prompt` is for an agent's input box.

- Exit 1 `blocked`: the tab is waiting on a person (a permission or question dialog, or a password prompt), and nothing was written, because the text and its Enter would have answered the dialog. Read the tab with `tab dump` and deal with the dialog first. `--force` writes anyway; a tab can read as waiting with no dialog on screen, and `tab dump` shows which it is.
- Exit 1 `closed`: the tab went away after the prompt was written (its agent exited, or someone closed it). Do not prompt it again; read what it left behind.
- Exit 4 `stalled`: the text and the Enter **were** written, but the tab did not reach `running` within `--activity-timeout`. Read the tab before sending anything again. If your text is still sitting in the agent's input box, send Enter on its own to that tab: `roostctl tab send --tab N --bytes '\r'`.

Two caveats. The gate is **temporal, not causal**: it only checks that the tab reached `running` after the prompt, not that this prompt is what caused it. And a tab whose agent reports nothing to Roost (no hooks installed, and not one of the agents that report directly) never reaches `running`, so the gate ends in `stalled` by design.

### Read what happened

`tab dump` prints the tab's screen, one line per row; `--scrollback` adds that many history rows above it, and `--json` adds the size and cursor. `tab list --json` holds every project and tab with its `state`:

```bash roost-recipe
roostctl tab dump --tab N --scrollback 200
roostctl tab list --json | jq --arg id N '.projects[].tabs[] | select(.id == $id) | {title, state, has_notification}'
```

### Wait for the first of several tabs

`wait` takes several tabs and several states, and returns at the first tab that is in one of the states, naming it. With `--gone` it also returns when one of the tabs closes:

```bash roost-recipe
roostctl wait --tab 11,12,13 --state idle --state needs_input --gone --timeout 540 --json
```

Exit 0 prints `tab_id` (the tab that ended the wait), `reason` (`state` or `gone`), and `tabs`, with every watched tab's state and its agent's status. Exit 4 is the timeout. A tab that is already in a listed state when you call ends the wait at once, so list only the tabs you are still waiting on. `--text` works on one tab only. `wait` gives up after 5 seconds when you leave out `--timeout`.

### Watch for attention

`events` prints one JSON line per event until the stream ends, which may be never, so always bound it with `timeout`. A `tab.state_changed` event with `data.state` of `needs_input` means the tab's agent is waiting on the user or its turn failed, so read the tab before responding; `notification.fired` is a notification raised on the tab:

```bash roost-recipe
set -o pipefail
timeout 30 roostctl events --tab N | jq -c 'select(.event == "notification.fired" or (.event == "tab.state_changed" and .data.state == "needs_input"))'
```

With `pipefail` the exit tells the endings apart: 124 when `timeout` stopped the stream, 0 when the stream ended on its own (Roost switched its local backend, or a session stopped), and `roostctl`'s own code when it failed.

`events` is for watching, not for waking up. Do not pipe it into `head -n 1` to stop at the first match: the programs before `head` only notice the closed pipe when they next write, so the pipeline returns at a later event, or at its timeout. To block until something happens, use `wait`.

### Tell the user

`notify` raises a notification on a tab, for the person using Roost. Put it on the tab the news is about, usually your own, which inside a Roost tab is `$ROOST_TAB_ID`. Outside Roost that variable is unset, so the second line passes an empty `--tab` and exits 2:

```bash roost-recipe
roostctl notify --tab N --title 'Tests finished' --body 'make test exited 0'
roostctl notify --tab "$ROOST_TAB_ID" --title 'Review ready' --body 'Findings are in REVIEW.md'
```

A notification is not a message to another agent: it is not kept anywhere, so one raised while nobody is listening is gone.

### Coordinate other agents

When the user asks you to run other agents in Roost tabs and coordinate them, read [references/orchestrating-agents.md](references/orchestrating-agents.md) before opening anything. If you cannot open that file, this prints it:

```bash roost-recipe
roostctl skill show orchestrating-agents
```

It has the whole procedure, with commands that were run as written. The rules it rests on:

- **Each worker appends its results and questions to its own report file and ends its turn.** That file is the record.
- **A tab's state tells you when to look, never what happened.** Block on all the workers with one multi-tab `wait`, and after every return or timeout read every report file.
- **Answer a worker with `tab prompt --until running`.** The worker does not wait or poll.
- **`notify` is for the user**, not for passing messages between agents.

### Call an op no verb covers

`rpc` calls an operation by name, with its params as a JSON object, and prints the result as JSON. It is for an op that `identify --json`'s `ops` lists and this `roostctl` has no verb for, such as one a newer Roost added. Today every op an agent needs has a verb, so prefer the verb. The line below only illustrates the call's shape, on an op the `identify` verb already covers; the wire format is at <https://charliek.github.io/roost/reference/ipc/>:

```bash roost-recipe
roostctl rpc identify '{}'
```

`roostctl schema` prints the pinned JSON Schema for every op and event, with no socket needed — check a field's shape there before an `rpc` call or before hand-crafting raw-socket traffic.

## Rules

- Never run the bare `roost` binary: it is the desktop app, not the CLI. It starts a second UI, or without a display it crashes and can hold the session's state lock. `roostctl` is the CLI.
- Always pass `--tab`. Without it, `notify`, `set-title`, `tab set-state`, `tab clear-notification`, `tab close`, `tab send`, `tab resize`, `tab focus`, `tab report`, `tab prompt`, and `tab take-size` act on `ROOST_TAB_ID`, which inside Roost is your own tab, and exit 2 when it is unset or empty. `tab dump` and `wait` also use `ROOST_TAB_ID` first, but when it is unset or empty they fall back to the UI's active tab, whichever tab the user last clicked.
- Parse ids from `--json` output. Never derive them from sidebar order, tab titles, or examples.
- Never pass `--focus` or run `tab focus` unless the user asked to switch tabs. Opening a tab with `--no-activate` leaves the user's selection where it was; without it, opening may select the tab. A server that does not know the flag (an old Roost) refuses `tab open` with `unknown-field`; no tab is opened then, so re-read `tab list --json` rather than assuming one exists.
- Never close a tab or delete a project you did not open, unless the user explicitly asked.
- A `wait` timeout does not prove the input was not delivered or the command did not run. Read the tab with `tab dump` before sending anything again. On a tab under heavy load (a parallel build, say) `wait --text` can also give up with "tab.dump did not answer"; retry it.
- `rpc` is not a way around `--tab`. Use the named verb for anything a verb covers, and only put ids in `rpc` params that you parsed from JSON.
- Never call the test seams `identify` may list (`app.*`, `tab.feed_*`, `tab.capture_pty_input`).
- Do not run `roostctl session stop`, `roostctl agent install`, or `roostctl agent uninstall` unless the user asked for exactly that.
- `busy` is the one server code worth retrying: it means a local-backend switch is in flight. An older Roost without `busy` refuses the same switch as `host-unavailable` instead; when `identify --json` still shows `local_backend_switch`, treat that the same as `busy`. `roostctl open` refuses a switch in flight as `busy` (exit 1) too, before it creates anything; a `busy` from `open --focus` can come after the tab was opened, so list tabs before retrying it. `wait`, `tab prompt`, and `events` already hold off on both refusals themselves, so this retry rule is for every other verb: poll `identify --json` until `local_backend_switch` is absent, then retry, re-reading any tab or project id first.
- Branch on the exit code and the error `code`, never on the message. Exit 0 is success; every failure that prints an error envelope is one of these (the `agent` verbs' partial failure above prints none):

| Exit | `code` | Meaning |
|---|---|---|
| 2 | `usage` | A bad command line, including a tab-changing verb given no `--tab` and no `ROOST_TAB_ID` |
| 1 | `no-target` | No Roost is listening at any known socket |
| 1 | `ambiguous-target` | Several Roost UIs are running; pass `--target` |
| 1 | `connection` | The socket failed or the stream dropped, or a call went unanswered for 30s under `--no-timeout`; a `wait` across a restart, a backend switch, or a session stop ends here, so re-read ids |
| 1 | the server's own | The server refused (`not-found`, `invalid-param`, `unknown-op`, `busy`, …); its code is passed through verbatim |
| 1 | `unsupported` | This Roost does not serve an op the verb needs, such as `wait` against a Roost with no event stream |
| 1 | `checks-failed` | `roostctl doctor` found a failing check |
| 1 | `failed` | Something local outside the socket failed: a file, a binary, `$HOME` |
| 1 | `blocked` | `tab prompt` wrote nothing: the tab is waiting on a person. Read it with `tab dump`, or pass `--force` |
| 1 | `closed` | `tab prompt`'s tab went away after the prompt was written. A `not-found` from `tab prompt` means nothing was written |
| 3 | `not-running` | `roostctl session status` found no session running |
| 4 | `timeout` | `wait`'s or `tab prompt`'s condition did not hold before `--timeout` |
| 4 | `stalled` | `tab prompt` wrote the prompt, but the tab reached no `running` within `--activity-timeout` |
