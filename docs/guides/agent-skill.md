# Agent Skill

Roost ships a skill — `skills/roost/` in the repo — that
teaches a coding agent to drive a *running* Roost through `roostctl`:
open a project tab running a command, send it input, read its screen,
wait on its state, watch events, and notify the user. A second file in
it, `references/orchestrating-agents.md`, is the procedure for one
agent running several others in tabs; [Coordinating
Agents](coordinating-agents.md) describes that use. It's the
outbound half of driving Roost from an agent; see [Relation to agent
integration](#relation-to-agent-integration) below for the other half.

## Scope

The skill's own description states its triggering rule plainly, and
it's deliberately narrow: use it only when the user mentions Roost, or
asks to open, inspect, drive, or wait on a Roost tab or project (which
includes asking to start a worker session in a Roost tab, or to run
tasks in parallel or orchestrate agents in Roost tabs) — never
merely because a task could benefit from a background terminal, a
second shell, or parallel work in general. It also requires a running
Roost: the skill's first instruction is to check with `roostctl
identify`, and to stop and report the error if that fails, rather than
starting Roost or guessing a socket path.

## Install

**Inside a Roost tab, Claude Code already has it.** Roost hands Claude
Code its `roost` plugin through the tab environment
(`CLAUDE_CODE_PLUGIN_DIRS`), and that plugin carries this skill beside
Roost's hooks, as `roost:roost`. There is nothing to install and nothing
is written to `~/.claude`. The copy is the one built into this Roost, so
it always matches the `roostctl` it drives. See [Agent
integration](agents.md).

All three install routes use `skills/roost/`, including its
`references/orchestrating-agents.md` file. Choose one installer per
destination and use it for updates. The repository can be ahead of your
installed Roost.

### Install from the CLI

Use the skill bundled with your version of `roostctl`. Installation and
updates work offline, even when Roost is closed.

```bash
roostctl skill install
```

The command writes `~/.agents/skills/roost/` for Codex, Cursor, Antigravity
and Craze. It also creates a relative link at `~/.claude/skills/roost`
(or `$CLAUDE_CONFIG_DIR/skills/roost`), creating missing directories even
on a machine without Claude Code.

- **Already using the Roost plugin?** Pass `--no-claude` to avoid seeing
  both `roost` and `roost:roost`. This leaves any existing link alone.
  If the installer detects the plugin while managing the link, it prints
  a note explaining how to remove the duplicate link.
- **Installing for one project?** Run `roostctl skill install --project`
  in that directory. It writes `./.agents/skills/roost/`. Add `--claude`
  for a `./.claude/skills/roost` link there too.

**After upgrading Roost, repeat the same command** with the same flags
and, for a project, in the same directory. It reports `updated` when the
version, files or link change and `unchanged` when they already match.
If an older install skipped a missing Claude directory, the next default
install adds the link. Pass `--no-claude` to keep the previous layout.

**To see where a copy stands**, run `roostctl skill status`. It says which
version wrote it and whether it was edited or is out of date.

**To remove it**, run `roostctl skill uninstall`. That takes the copy and
the Claude Code link to it, and asks for `--force` if you edited the copy.

The CLI refuses to replace a copy installed by another tool without
`--force`. Back up local edits before switching installers. The
[CLI reference](../reference/cli.md#skill-install) covers ownership,
rollback, flags and JSON output.

### Install with npx

The [skills CLI](https://skills.sh) installs the repository's copy for
the agents you select. Install it in your project with the first command.
Run the second command from that project when you want to update it.

```bash
npx skills add charliek/roost --skill roost
npx skills update roost --project
```

For a user install, add `-g` to the first command and use
`npx skills update roost -g` to update it. The repository marks its
platform testing skills as internal so only `roost` is offered by default.

### Install the Claude Code plugin

In Claude Code, install the marketplace plugin for the namespaced
`roost:roost` skill.

```text
/plugin marketplace add charliek/roost
/plugin install roost@roost
```

To refresh the marketplace and update the plugin, run these commands in
a shell and restart Claude Code.

```bash
claude plugin marketplace update roost
claude plugin update roost@roost
```

The marketplace plugin and the plugin Roost hands its tabs share the
name `roost`, so inside a Roost tab Claude loads only one of them, and
`claude plugin list` showing both `roost@roost` and `roost@inline` is
normal. Both package `skills/roost/` from their respective versions.

To use the skill, [install Roost](https://github.com/charliek/roost#install)
and start it before asking an agent to drive it.

## `roostctl skill show`

Prints the `SKILL.md` built into your `roostctl`, byte for byte what
`roostctl skill install` from the same binary writes (the routes that
fetch the repository can carry a newer copy) — useful for reading it
without installing anything, or for an agent that wants to fetch it
directly rather than through a plugin system:

```bash
roostctl skill show              # the skill as markdown, on stdout
roostctl skill show --json       # {"topic": "roost", "format": "markdown", "content": "..."}
```

Give it a reference file's name to print `references/<name>.md` instead
of `SKILL.md`: `roostctl skill show orchestrating-agents` is the one
there is today.

It needs no running Roost — an agent has to be able to read the skill
before it can check whether one is running. Bare `roostctl skill` prints
help naming its verbs; up to Roost 0.1.0 it printed the skill
itself.

## `roostctl --help` is the syntax authority

The skill deliberately does not bake `roostctl`'s flags and subcommand
shapes into its own text. It tells the agent to read `roostctl --help`
(and the `--help` of whichever verb it's about to use) before that
verb's first call, and never to probe a verb by guessing at required
flags. That's what keeps the skill from drifting out of sync with the
CLI it drives: the skill states the *rules* (which verb for which
task, the target policy, the exit-code table, the recipes), and the
installed `roostctl` states the *syntax*.

## Relation to agent integration

The skill and [agent integration](agents.md) are the two directions of
the same relationship:

- **Agent integration is inbound.** An agent running *inside* a Roost
  tab — Claude Code, Codex, and the others that guide covers — reports
  its own state to Roost, so the tab dot, the sidebar rollup, the Agents
  panel and desktop banners reflect what that agent is doing.
- **The skill is outbound.** An agent — the same one, or a different
  one, running anywhere it can reach the socket — drives Roost: opens
  tabs, sends input, reads output, waits on state, gets notified.

A Claude Code instance running inside a Roost tab has both from the same
plugin: its own turns show up on the tab dot, and the skill lets it open
*other* tabs and orchestrate them. Switching Claude Code off under
**Agent Integration…** removes both from new tabs. Anywhere else, the
skill installs on its own and needs no hooks.
