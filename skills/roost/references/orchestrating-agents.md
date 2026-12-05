# Orchestrating agents in Roost tabs

Read this when the user asks you to run other coding agents in Roost tabs and coordinate them: start a worker session in a new tab, hand out several tasks to run in parallel, check on them, answer them, and close up when they are done.

Roost gives you the pieces: a tab per worker, each tab's state, a way to block until the first worker needs you, and a way to type a reply. It does not schedule, retry, or keep a list of your workers. You are the coordinator, and the procedure below is the whole of it.

The commands here were run against Claude Code 2.1.337 and Antigravity CLI 1.5.24. Other agent CLIs work the same way as far as Roost is concerned; check their own flags with `--help`.

## What you need

These recipes need a `roostctl` newer than 0.1.0. Check before you rely on them:

```bash
roostctl wait --help
roostctl open --help
```

`wait --help` must say `--tab` can be given several times, and `open --help` must list `--shell`. If they do not, this Roost is older than this file, and three things change: start agents with `-- "$SHELL" -ic 'exec claude …'` instead of `--shell`; instead of the waits below, which list several tabs and repeat `--state`, read each tab's `state` from `roostctl tab list --json`, once a minute while workers run; and pass a reply to `tab prompt` as its argument, since `--file` is missing too.

Settle three things with the user before opening anything, unless they already said: how many workers and which agent and model each runs, which directory each works in (separate git worktrees if they will edit the same repository), and whether you may accept a "trust this folder" prompt on their behalf.

## The protocol

Four rules. The rest of this file is how to carry them out.

1. **Each worker has a report file, and that file is the record.** A worker that has a result, a question, or a problem it cannot get past appends a numbered section to its file and ends its turn.
2. **A tab's state tells you when to look, never what happened.** After every wake-up and every timeout, read every worker's report file and handle each section you have not handled yet.
3. **You answer by prompting the worker's tab.** The worker does not wait or poll; your answer is its next prompt.
4. **`roostctl notify` is for the user, not for agents.** A notification is not kept anywhere: one that fires while nobody is listening is gone, and Roost can drop one raised on the tab the user is looking at.

Use the report files however small the tasks are. A tab's screen is not a record: it wraps and scrolls, an agent redraws it, and it is gone when the tab closes. Nothing a worker reports can be lost this way, because the file is still there whenever you look. The longest a report can wait is one wait timeout: a worker that stops while a background command of its own is still running keeps reading `running`, so you only see its report at your next check-in.

## 1. Set up the run

Make a directory for the run, and write one brief per worker into it. A long prompt quoted on a command line is where mistakes happen; a file is not.

```bash
run="$PWD/.roost-run"
mkdir "$run"
```

`mkdir` fails when the directory is left from an earlier run. Move that one aside, or use another name everywhere below: old report files must not be read as this run's.

Each worker's report file goes **inside that worker's own working directory**, because an agent can write there without asking for permission and may have to ask anywhere else. When the workers share your directory, the one `.roost-run` holds every brief and every report. When a worker has its own directory or git worktree, its report file is `.roost-run/<name>-report.md` under that directory: make that `.roost-run` with `mkdir` too, once per directory and before you start any worker in it, so that one left there by an earlier run fails the same way and its old report is never read as this run's. Keep the directory out of commits by adding `.roost-run/` to the repository's exclude file, the one `git rev-parse --git-path info/exclude` names (in a linked worktree `.git` is a file, so `.git/info/exclude` is not it).

Every brief needs the task, the directory to work in, and the reporting rules. Use this text for the rules, with the worker's name and file filled in:

```text
You are worker-a, one of several agents working in parallel. A coordinator in another
terminal tab started you and reads your report file. Nobody is watching this screen.

Reporting:
- Your report file is /path/to/.roost-run/worker-a-report.md. Append to it; never rewrite it.
- When you finish, or reach a question you cannot settle yourself, or cannot get past
  something, append a section headed "## N done", "## N question" or "## N blocked",
  where N is 1 for your first section, 2 for your second, and so on. Put what the
  coordinator needs to know under it, and end your turn.
- Before you end a turn, stop every background command you started. While one is still
  running, the coordinator cannot see that you stopped.
- Do not wait or poll for an answer. It arrives as your next prompt.
- Do not use roostctl notify to reach the coordinator, and do not open, close or type
  into other tabs.
```

## 2. Start the workers

`--shell` runs the agent through the user's interactive shell, so it is found on the same `PATH` a normal tab has. `--hold` keeps the tab open at a shell if the agent exits, so you can read what it left. `--no-activate` leaves the user's own tab selected. The prompt is one line that points at the brief, and the last line waits until the agent has started:

```bash roost-recipe
out=$(roostctl open --project X --cwd "$PWD" --title worker-a --shell --hold --no-activate --json -- claude --name worker-a "Read $PWD/.roost-run/worker-a-brief.md and do what it says.") || exit 1
tab=$(printf '%s' "$out" | jq -er .tab.id) || exit 1
roostctl wait --tab "$tab" --state running --state needs_input --state idle --timeout 60 --json
```

Everything after `--` is the agent's own command line, passed as separate words. For Claude Code, `--name` titles the session, `--model` picks the model, and `--remote-control worker-a` makes the session reachable from the user's other devices. Antigravity takes its first prompt with `-i`:

```bash roost-recipe
out=$(roostctl open --project X --cwd "$PWD" --title worker-b --shell --hold --no-activate --json -- agy -i "Read $PWD/.roost-run/worker-b-brief.md and do what it says.") || exit 1
tab=$(printf '%s' "$out" | jq -er .tab.id) || exit 1
roostctl wait --tab "$tab" --state running --state needs_input --state idle --timeout 60 --json
```

Keep each tab's id next to its worker's name. Do not skip the wait that ends each launch: a tab reads `none` until its agent's first report, and step 3 takes `none` to mean the agent exited. What it tells you:

- `running`: the agent took its prompt and is working. `idle` means it has already finished its first turn.
- `needs_input` this early is nearly always the agent asking whether to trust the folder, which it does for any directory it has not seen, a new worktree included. Read the tab (`roostctl tab dump --tab N`). Trusting a folder is the user's decision unless they gave it to you. To answer, send the keys the dialog asks for with `tab send`; do not assume Enter means yes. Claude Code's dialog has "No, exit" selected, so a bare Enter declines, the agent exits, and the tab reads `none`.
- Exit 4: the agent did not start, or it reports nothing to Roost. `roostctl tab dump --tab N --scrollback 40` shows which: a command that was not found (`--shell` finds programs, not shell aliases or functions), or an agent sitting at its prompt whose tab stays `none` (see the last section).

## 3. Wait for the first worker that needs you

One command blocks until any worker stops working, and names it:

```bash roost-recipe
roostctl wait --tab 11,12,13 --state idle --state needs_input --state none --gone --timeout 540 --json
```

It returns as soon as one tab is in a listed state or has closed, including a tab that was already there when you called it. On exit 0 the JSON's `tab_id` is the tab that ended the wait, `reason` is `state` or `gone`, `satisfied.state` is the state it was seen in, and `tabs` has every watched tab with its `state`, its agent's `status` (for a block, what it is waiting on) and `last_report_age_s`. Exit 4 is the timeout: nothing is printed on stdout, and the error on stderr names each tab's state.

**Whichever way it ends, read every worker's report file before anything else** (`cat "$PWD"/.roost-run/*-report.md` when they share your directory), then act on the tab it named:

| What you got | What it means | What to do |
|---|---|---|
| `idle` | The worker's turn ended | Its report file should have a new section. If it does not, read the tab (`tab dump --scrollback 60`): it may have stopped without reporting, or said it will carry on later, which it will not do unprompted. Prompt it. |
| `needs_input` | A permission or question dialog is up, or the turn failed | `tabs[].status` and `tab dump` say which. Answer a dialog with `tab send` if the decision is yours, otherwise ask the user. Prompt a failed turn to retry it. |
| `none` | The agent itself exited and the tab is back at a shell | Read the tab for why (a crash, a usage limit, `/exit`). Start it again in the same tab or tell the user. |
| `gone` | The tab was closed | Take it out of your list and tell the user. |
| exit 4 | Nobody stopped within the timeout | Do the check-in in step 5. |

Two things about the list of tabs:

- **List only the tabs you are still waiting on.** The wait reports a tab that is in a listed state right now. A worker you have finished with stays `idle`, so leave it out, or the next wait returns it at once.
- A worker you just prompted is `running` again, so it goes back in the list.

Give the wait a timeout shorter than the longest your own harness lets one command run (Claude Code allows ten minutes when you ask for it, so 540 seconds fits), and raise the command's own time limit to match. If your harness tells you when a background command finishes, you can run the wait in the background instead and keep working. Keep the timeout near ten minutes either way: it is also how often you check for workers that are stuck.

Do not build this out of `roostctl events` piped into `head -n 1`. That pipeline does not return at the first matching event: the programs before `head` only notice the closed pipe when they next write, so it returns at a later event, or at its timeout.

## 4. Answer a worker

Write the answer to a file when it is more than a line, and prompt the worker with it:

```bash roost-recipe
roostctl tab prompt --tab N --until running --timeout 30 --file "$PWD/.roost-run/worker-a-answer-2.md"
roostctl tab prompt --tab N --until running --timeout 30 'Yes, use the staging database. Carry on.'
```

`--until running` returns as soon as the worker starts its turn, so you are not held for the whole of it. A prompt sent while a turn is running is queued by the agent and read when it gets to it.

- Exit 0: the tab is `running`. Either your prompt started a turn, or a turn was already under way and your prompt is queued behind it.
- Exit 1 `blocked`: the tab is waiting on a person (a dialog, or a password prompt) and nothing was written, because your text and its Enter would have answered the dialog. Read the tab and deal with the dialog first. `--force` writes anyway; use it only when `tab dump` shows there is no dialog.
- Exit 1 `closed`: the worker's tab went away after your prompt was written, so the worker is gone. Read its report file: it is the record of what the worker did. Take the tab out of your list and tell the user.
- Exit 4 `stalled`: the text **was** written, but no turn started in time. Read the tab before doing anything else, and do not prompt again blind. If `tab dump` shows your text still sitting in the agent's input box, it only lacks its Enter: `roostctl tab send --tab N --bytes '\r'`.

## 5. Check in when the wait times out

No worker stopped, which is normal for long tasks and also what a stuck worker looks like. Read the report files, then look at each tab's state, its agent's last status line, and how long ago the agent last reported anything. A wait that lists every state and checks once prints exactly that:

```bash roost-recipe
roostctl wait --tab 11,12,13 --state running --state idle --state needs_input --state none --gone --timeout 0 --json | jq -r '.tabs[] | [.tab_id, (.state // "closed"), (.status.msg // .detail // "-"), "\(.last_report_age_s // "-")s"] | @tsv'
```

A long silence is not proof of trouble, since a build or a test run reports nothing while it works. Read the tab of any worker that has been silent longer than its task explains (`roostctl tab dump --tab N --scrollback 60`). The cases that have happened:

- **`running`, but waiting on something that will never end**, such as a loop that waits for a process whose name matches its own command line. Interrupt it with `roostctl tab send --tab N --bytes '\x1b'` and prompt it with what you saw.
- **`running`, but the agent's account hit a usage limit.** Its work stopped mid-step and may be uncommitted. Tell the user; do not start a replacement on top of half-finished changes.
- **`running` after it wrote a report**, because it left a background command going. Handle the report; the tab catches up when the command ends.

## 6. Finish

Read a worker's report before you close its tab, every time: the state that ended your wait does not say the work was done, and a closed tab's screen is gone. When its last section is `done` and you have what you need from it, close the tab. Close only tabs you opened:

```bash roost-recipe
roostctl tab close --tab N
```

Then tell the user what each worker did, where its report file is, and anything left undone. If they are not watching your tab, raise a notification on it:

```bash roost-recipe
roostctl notify --tab "$ROOST_TAB_ID" --title 'Workers finished' --body '3 of 3 done; summary in .roost-run/summary.md'
```

## Things Roost does not do for you

- **Shared resources.** Workers in separate worktrees still share ports, databases and containers. Put a rule in the briefs (who may run the dev stack, and when).
- **Slash commands.** To run one in a worker, send it with its Enter in one write and wait for its confirmation: `roostctl tab send --tab N --bytes '/rename worker-a\r'`. `tab prompt` is for prompts that start a turn.
- **An agent that reports nothing to Roost** reads `none` the whole time, so with `--state none` in the list its tab ends every wait at once. Leave such a worker's tab out of the wait and read its report file at each timeout; if every worker is like that, wait on `--gone` alone, which returns when a tab closes or at the timeout.
- **A tab on a remote host** (`h2.7`) cannot be waited on or prompted with these verbs.
