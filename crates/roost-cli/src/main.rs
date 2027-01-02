//! roostctl — shell-integration CLI for the Roost UIs (Mac, Linux, and Iced).
//!
//! Talks JSON over a Unix-domain socket directly to the running UI
//! process; there is no daemon. The wire format is documented in
//! `docs/reference/ipc.md`. Subcommands mirror the gRPC-era surface
//! so existing scripts, Claude hooks, and shell aliases keep working:
//!
//!   roostctl notify --title TITLE [--body BODY] [--tab ID]
//!   roostctl set-title --title TITLE [--tab ID]
//!   roostctl identify
//!   roostctl wait [--tab ID] {--state S | --text T | --gone} [--timeout SECS | --no-timeout]
//!   roostctl events [--tab ID]
//!   roostctl tab focus [--tab ID]
//!   roostctl tab list
//!   roostctl tab set-state --state STATE [--tab ID]
//!   roostctl tab open --project-id N [--cwd … | --cwd-from-tab ID | --here] [--after-tab ID] [--focus | --no-activate] [--hold] [--shell] [-- <cmd…>]
//!   roostctl tab close [--tab ID]
//!   roostctl tab send [--tab ID] --bytes 'echo hi\n' [--raw]
//!   roostctl tab send [--tab ID] --bytes-base64 BASE64
//!   roostctl tab send-file --tab ID PATH…
//!   roostctl tab prompt --tab ID <text> [--activity-timeout S]
//!     [--until STATE]... (--timeout S | --no-timeout)
//!   roostctl tab resize [--tab ID] --cols N --rows N
//!   roostctl tab reorder --project-id N --order id1,id2,id3
//!   roostctl tab clear-notification [--tab ID]
//!   roostctl tab report --tab N --source S --session-id ID
//!     (--claim|--preserve|--release) [--lifecycle L] [--if L]...
//!     [--attention set|clear|preserve] [--severity info|warn|error]
//!     [--title T] [--body B] [--detail D] [--metadata KEY=VALUE]...
//!   roostctl project {list,create,ensure,rename,delete,reorder}
//!   roostctl open --project NAME [--cwd …] [--title T] [--focus | --no-activate] [--hold] [--shell] [-- <cmd…>]
//!   roostctl palette {open,state,query,activate,dismiss}
//!   roostctl screenshot [--out PATH] [--scale 1|2]
//!   roostctl render-stats [--reset]
//!   roostctl agent-hook AGENT
//!   roostctl agent {ensure,set,install,uninstall,status}
//!   roostctl agent set <list|off> --local
//!   roostctl claude-hook EVENT
//!   roostctl claude install        (alias of `agent install claude`)
//!   roostctl session {start,stop,status}
//!   roostctl host {add,list,remove,connect,disconnect}
//!     add: --label, --target, [--verify]; the last three: --id
//!   roostctl rpc <op> [params]
//!   roostctl skill {show [REFERENCE],install,status,uninstall}
//!
//! `--json` is global: every verb but the two hooks prints one JSON
//! document with it, and every failure goes through [`CliError`]'s one
//! renderer. `[--tab ID]` falls back to `ROOST_TAB_ID`; a verb in
//! [`MUTATING_TAB_VERBS`] refuses without either.
//!
//! Target selection (which UI socket to dial):
//!   --socket PATH           (highest precedence)
//!   ROOST_SOCKET env var
//!   --target {mac,linux,iced,session} (resolves to that profile's canonical socket)
//!   ROOST_BUNDLE_PROFILE    (same effect as --target, `mac`/`linux`/`iced` only)
//!   auto-detect             (probes all distinct UI paths; fails on ambiguity)
//!
//! See `crates/roost-ipc/src/target.rs` for resolution logic. `session`
//! is explicit-only (#475): it never rides `ROOST_BUNDLE_PROFILE` and
//! auto-detect never probes its socket. `session start|stop|status`
//! (see [`session`]) still bypass this ladder entirely and address the
//! session profile's socket directly, since `start` must work when
//! nothing is listening yet. Any other op reaches a session either via
//! `--target session` or an explicit `--socket`.
//!
//! Inside a local session tab `ROOST_SOCKET` names that session. There,
//! with no `--socket` or `--target`, every verb but the hooks, `events`,
//! `wait` and `tab prompt` goes to the window that owns the session
//! instead (see [`window`]).

#[macro_use]
mod stdout;

mod agent_install;
mod cli_link;
mod doctor;
mod error;
mod events;
mod host;
mod opener;
mod prompt;
mod report;
mod session;
mod skill_install;
mod wait;
mod window;

use std::ffi::OsString;
use std::io::{IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use base64::prelude::*;
use clap::{Parser, Subcommand, ValueEnum};
use serde::de::DeserializeOwned;
use serde::Serialize;

use roost_agent::claude::{canonical_hook_event, claude_event_to_reports};
use roost_agent::hook::{self, hook_payload, parse_tab_id, payload_event_name};
use roost_agent::Agent;
use roost_agent_install::Guard;
use roost_ipc::agent::TabAgentReportParams;
use roost_ipc::messages::ops;
use roost_ipc::messages::{
    AppRenderStatsParams, AppRenderStatsResult, IdentifyParams, IdentifyResult, MemoryUsage,
    NotificationCreateParams, PaletteActivateParams, PaletteItemView, PaletteOpenParams,
    PalettePresentParams, PalettePresentResult, PaletteQueryParams, PaletteStateResult,
    ProjectCreateParams, ProjectCreateResult, ProjectDeleteParams, ProjectEnsureParams,
    ProjectEnsureResult, ProjectRenameParams, ProjectReorderParams, ScreenshotParams,
    ScreenshotResult, TabAgentReportResult, TabClearNotificationParams, TabCloseParams,
    TabDumpParams, TabDumpResult, TabFocusParams, TabListResult, TabMemoryUsageParams,
    TabMemoryUsageResult, TabOpenParams, TabOpenResult, TabReorderParams, TabResizeParams,
    TabSendFileParams, TabSendFileResult, TabSetStateParams, TabSetTitleParams, TabState,
    TabTakeSizeParams, TabTakeSizeResult, TabWriteParams, WireProjectRef, WireTabRef,
};
use roost_ipc::paths::BundleProfileKind;
use roost_ipc::session_launch::timeout_scale;
use roost_ipc::target::{TargetEnv, TargetSelector};
use roost_ipc::IpcClient;

use crate::error::CliError;
use crate::window::Environment;

const CLIENT_NAME: &str = "roostctl";

/// The verbs that change a tab, spelled the way a user types them.
///
/// Each takes its tab from `--tab` or `ROOST_TAB_ID` and otherwise exits
/// 2 `usage` before dialling ([`require_tab`]): the UI's active tab is
/// whatever a person last clicked, which is no answer for a command that
/// writes to it. The read-only `tab dump` and `wait` keep that fallback
/// ([`active_tab`]).
///
/// `tab send-file` is not listed because clap itself requires its
/// `--tab`. Neither are `agent-hook` and `claude-hook`: they take no
/// `--tab`, and the id their reports carry in the payload comes from
/// `ROOST_TAB_ID` alone — a hook without one sends nothing and still
/// answers `{}`.
const MUTATING_TAB_VERBS: &[&str] = &[
    "notify",
    "set-title",
    "tab set-state",
    "tab clear-notification",
    "tab close",
    "tab send",
    "tab resize",
    "tab focus",
    "tab report",
    "tab prompt",
    "tab take-size",
];

/// The pinned JSON Schema bundle `roostctl schema` prints:
/// `roost_ipc::schema::bundle_json()`, checked in at
/// `docs/reference/api/roost-ipc.schema.json` and kept byte-identical to
/// it by `schema_pin_test.rs`, so the binary and the file cannot drift.
const SCHEMA: &str = include_str!("../../../docs/reference/api/roost-ipc.schema.json");

const NO_TAB: &str = "no --tab and ROOST_TAB_ID is unset; refusing to guess the active tab for \
                      a command that changes it — `roostctl tab list` shows ids";

#[derive(Parser, Debug)]
#[command(
    name = "roostctl",
    version,
    about = "Roost shell-integration CLI",
    long_about = "Roost shell-integration CLI.\n\n\
                  Bare tab and project ids mean whichever backend the UI \
                  runs its own tabs on. With `local-backend = session` the \
                  UI hands those ops to the local `roost-session` and \
                  answers with the session's reply, so `--tab 7` names a \
                  session tab, and so does the active tab `tab dump` and \
                  `wait` fall back to; `--tab h<n>.<id>` still names a saved \
                  host's tab and is never re-addressed. `roostctl identify` \
                  prints the backend and the session socket. Inside a \
                  session tab, whose ROOST_SOCKET names the session, a \
                  verb goes to the window that owns it, except the hooks, \
                  events, wait and tab prompt; --socket or --target keeps \
                  it on the socket named.\n\n\
                  A command that changes a tab (notify, set-title, tab \
                  set-state, tab clear-notification, tab close, tab send, \
                  tab resize, tab focus, tab report, tab prompt, tab \
                  take-size) needs \
                  --tab or ROOST_TAB_ID, which every Roost tab sets; \
                  without either it exits 2.\n\n\
                  Exit codes: 0 ok, 1 failed, 2 usage, 3 `session status` \
                  found no session, 4 `wait` or `tab prompt` ran out of \
                  time. A failure prints `roostctl: <code>: <message>` on \
                  stderr, or \
                  {\"error\":{\"code\",\"message\"}} under --json.",
    after_help = "Driving Roost from an agent? `roostctl skill show` prints the skill and \
                  `roostctl skill install` installs it for your agents; \
                  docs: https://charliek.github.io/roost/guides/automation/"
)]
struct Args {
    /// Explicit socket path. Highest precedence; overrides
    /// `--target`, `ROOST_SOCKET`, and auto-detect. Inside a local
    /// session tab, whose `ROOST_SOCKET` names the session, a verb goes
    /// to the window that owns it; `--socket` (or `--target`) keeps it
    /// on the socket named.
    #[arg(long)]
    socket: Option<PathBuf>,

    /// Which Roost UI to talk to when auto-detect would otherwise
    /// be ambiguous. `--socket` and `ROOST_SOCKET` both win over
    /// this; passing `--target` short-circuits the auto-detect
    /// probe so the call is also faster when you know. `session`
    /// addresses a headless `roost-session` daemon and is explicit
    /// only: auto-detect never probes it and `ROOST_BUNDLE_PROFILE`
    /// does not accept it — only `--target session` (or `--socket`
    /// pointed at its path) reaches one (#475).
    #[arg(long, value_enum)]
    target: Option<TargetArg>,

    /// Print the result as one JSON document on stdout, and a failure as
    /// `{"error":{"code","message"}}` on stderr. Accepted before or after
    /// the subcommand. `agent-hook` and `claude-hook` ignore it.
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    command: Cmd,
}

#[derive(ValueEnum, Debug, Clone, Copy)]
enum TargetArg {
    /// The macOS `Roost.app` (`~/Library/Caches/Roost/roost.sock`).
    Mac,
    /// The packaged Linux `roost`.
    Linux,
    /// A dev build: `roost-iced` from a dev tree, or a dev `Roost-Iced.app`.
    Iced,
    /// The headless `roost-session` daemon (#475). Explicit only —
    /// unlike the other three, this value has no `ROOST_BUNDLE_PROFILE`
    /// equivalent and is never a candidate for auto-detect; naming it
    /// here is the only way in besides `--socket`.
    Session,
}

impl From<TargetArg> for BundleProfileKind {
    fn from(t: TargetArg) -> Self {
        match t {
            TargetArg::Mac => BundleProfileKind::Mac,
            TargetArg::Linux => BundleProfileKind::Linux,
            TargetArg::Iced => BundleProfileKind::Iced,
            TargetArg::Session => BundleProfileKind::Session,
        }
    }
}

#[derive(Subcommand, Debug)]
enum Cmd {
    /// Fire a notification on a tab.
    ///
    /// Needs `--tab` or `ROOST_TAB_ID`: it never falls back to the UI's
    /// active tab.
    Notify {
        /// The notification's title.
        #[arg(long)]
        title: String,
        /// The notification's body.
        #[arg(long, default_value = "")]
        body: String,
        /// The tab: a bare id. Defaults to `$ROOST_TAB_ID`; exits 2 without
        /// either. A host tab (`h<host>.<id>`) is refused.
        #[arg(long, value_parser = LocalTab)]
        tab: Option<i64>,
    },
    /// Rename a tab (locks it from OSC overwrites).
    ///
    /// Needs `--tab` or `ROOST_TAB_ID`: it never falls back to the UI's
    /// active tab.
    SetTitle {
        /// The tab's new title.
        #[arg(long)]
        title: String,
        /// The tab: a bare id. Defaults to `$ROOST_TAB_ID`; exits 2 without
        /// either. A host tab (`h<host>.<id>`) is refused.
        #[arg(long, value_parser = LocalTab)]
        tab: Option<i64>,
    },
    /// Print the running UI's identity (socket, pid, active tab,
    /// version).
    Identify,
    /// Block until a tab reaches a condition, then exit 0 — the
    /// no-`sleep` synchronization primitive for scripts and tests. At least
    /// one of `--state` / `--text` / `--gone` is required; `--state` and
    /// `--text` must both hold when both are given, and `--gone` with
    /// `--state` is "a listed state, or closed". Exits 4 (`timeout`) if
    /// `--timeout` elapses first.
    ///
    /// Several tabs (`--tab 11,12 --tab 13`): the wait ends at the first
    /// that satisfies the conditions, the first in `--tab` order on a tie.
    /// A wait on several tabs, or on `--state` with `--gone`, prints one
    /// line naming the tab and how it ended (`tab 12: idle`, `tab 12:
    /// gone`); any other prints nothing. `--text` takes one tab.
    ///
    /// Event-driven where the tabs' socket streams its events: an
    /// in-process UI, or the local session `identify` names under
    /// `local-backend = session`. `--text` also re-reads the viewport every
    /// `--interval-ms`, since no event carries a tab's output. A Roost that
    /// serves no stream is refused, exit 1 (`unsupported`): `wait` does
    /// not poll. A lost stream is resolved again once, and
    /// the wait carries on only if the same process answers: tab ids do not
    /// carry across a local-backend switch or a restart, so either exits 1
    /// (`connection`), as do a second loss and a session that stops.
    ///
    /// `--json` prints `tab_id` (the tab that satisfied it), `satisfied`
    /// (`state`, `text` and `gone`, each `null` unless its flag was
    /// given), `after_ms`, `reason` (`state`, `text` or `gone`) and
    /// `tabs`, each watched tab as last seen.
    Wait(wait::Args),
    /// Print the event stream, one JSON line per event, until it ends.
    ///
    /// Each line is an event envelope, `{"event","data","revision"}` —
    /// the events of one commit share a `revision`, in order, and a commit
    /// with no events prints nothing. The stream's last line is its
    /// terminal envelope, `session.stopping` or `stream.ended` (no
    /// `revision`), and then it exits 0. A stream that drops or skips a
    /// revision exits 1 (`connection`); a server that does not serve the
    /// stream exits 1 with its own refusal.
    /// The one refusal not passed through is a local-backend switch in
    /// flight: that is waited out, with one line on stderr saying so.
    /// Always JSON, with or without `--json`.
    ///
    /// Reads the same source `wait` does: the UI's in-process stream, or
    /// the local session under `local-backend = session`.
    Events {
        /// Print only the events that name this tab (a bare id). Takes no
        /// default from `$ROOST_TAB_ID`: without it every event prints.
        #[arg(long)]
        tab: Option<String>,
    },
    /// Tab subcommands.
    ///
    /// A bare `--tab` (and the active tab `tab dump` falls back to when
    /// the flag and `ROOST_TAB_ID` are both absent) names a tab on
    /// whichever backend the UI runs its own tabs on — see `roostctl
    /// --help`. Every verb here that changes a tab needs `--tab` or
    /// `ROOST_TAB_ID` and exits 2 without either.
    #[command(subcommand)]
    Tab(TabCmd),
    /// Project subcommands.
    ///
    /// Bare project ids follow the same rule as `roostctl tab`: under
    /// `local-backend = session` they are the local session's projects.
    #[command(subcommand)]
    Project(ProjectCmd),
    /// Find-or-create a project by exact name, then open a tab in it —
    /// `project.ensure` followed by `tab.open` (plan 066 §3.2). The
    /// one-shot verb an agent skill reaches for instead of composing
    /// `project list` + `project create` by hand, which races another
    /// caller doing the same thing (#221): the two calls this makes are
    /// **not atomic** with each other, but each is atomic on the server,
    /// so two concurrent `open`s with the same `--project` converge on
    /// one project either way.
    ///
    /// Always prints `{"project","tab","created"}` — the ensured
    /// project, the opened tab, and whether the project was just
    /// created — with or without `--json`: this is an agent verb, not a
    /// human-typed one. `--cwd` defaults to `$PWD`, for both the ensure
    /// and the open. Without `-- cmd…` the tab opens the default shell,
    /// same as `tab open`; `--hold`, `--shell`, `--focus` and
    /// `--no-activate` compose exactly as they do there — `--focus` runs
    /// a follow-up `tab.focus` and nothing else ever does, and
    /// `--no-activate` asks `tab.open` itself to leave the selection
    /// where it was.
    ///
    /// Refuses `busy` (exit 1) while `identify.local_backend_switch`
    /// shows a switch in progress: the project set is mid-flight, so a
    /// name resolved against it may not hold. A `not-found` from the
    /// `tab.open` half (the project vanished between the two calls — a
    /// switch landing in that window, say) reaches the caller as the
    /// server's own refusal, unchanged.
    Open {
        /// The project's exact name. Created at `--cwd` if no project
        /// has it; found otherwise.
        #[arg(long)]
        project: String,
        /// Working directory for both the ensured project (if created)
        /// and the new tab. Defaults to `$PWD`.
        #[arg(long)]
        cwd: Option<String>,
        /// The new tab's title.
        #[arg(long, default_value = "roostctl")]
        title: String,
        /// Focus (activate) the new tab after opening.
        #[arg(long, default_value_t = false)]
        focus: bool,
        /// Open the tab without selecting it: the user's selection stays
        /// where it was. A server that predates the field refuses it
        /// with `unknown-field`.
        #[arg(long, default_value_t = false, conflicts_with = "focus")]
        no_activate: bool,
        /// Keep the tab open after the command exits, dropping to an
        /// interactive shell (mirrors `tab open --hold`). Only
        /// meaningful with a command.
        #[arg(long, default_value_t = false)]
        hold: bool,
        /// Run the command through your interactive `$SHELL`, so it finds
        /// what your shell's startup files put on `PATH` (mirrors `tab
        /// open --shell`). Needs a command after `--`.
        #[arg(long, default_value_t = false)]
        shell: bool,
        /// Command + args to run in the tab, after `--`. Empty ⇒ the
        /// default shell.
        #[arg(last = true)]
        argv: Vec<String>,
    },
    /// Command-palette subcommands: drive the overlay (open, inspect,
    /// filter, activate a row, dismiss). Activating a row runs the same
    /// command its keybind would — so this is also a command-dispatch
    /// surface, not just a UI poke.
    #[command(subcommand)]
    Palette(PaletteCmd),
    /// Capture a PNG of the running UI's whole window (sidebar, tabs,
    /// active terminal), rendered in-process. Writes to `--out` if
    /// given, otherwise raw PNG bytes to stdout. `--json` needs `--out`
    /// and prints `{"out","bytes"}`.
    Screenshot {
        /// File to write the PNG to. Omit to stream raw bytes to stdout.
        #[arg(long)]
        out: Option<PathBuf>,
        /// Pixel multiplier: `1` (logical size) or `2` (super-sampled).
        /// Out-of-range values are rejected by clap with exit code 2.
        #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u32).range(1..=2))]
        scale: u32,
    },
    /// Read the running UI's render-path counters — refresh/draw call
    /// counts, elapsed nanos, rows and cells walked, `fill_text` calls.
    /// The only way to measure the real draw path: it needs a live
    /// renderer no unit test can construct.
    RenderStats {
        /// Zero the counters after reading them, so the next read is a
        /// clean delta over whatever ran in between.
        #[arg(long)]
        reset: bool,
    },
    /// Claude Code hook entry point. Reads the JSON event payload
    /// from stdin (Claude's contract), dispatches state +
    /// notification ops to the running UI, and ALWAYS exits 0 with
    /// `{}` on stdout — Claude treats nonzero as a failed hook.
    ClaudeHook {
        /// Hook event name. Accepts Claude Code's own `hook_event_name`
        /// (`SessionStart`, `UserPromptSubmit`, `PreToolUse`,
        /// `PermissionRequest`, `PermissionDenied`, `PostToolUse`,
        /// `PostToolUseFailure`, `Notification`, `Stop`, `StopFailure`,
        /// `SessionEnd`) as well as the legacy CLI
        /// spellings this binary wrote into `claude-settings.json`
        /// before this event set existed (`session-start`,
        /// `prompt-submit`, `notification`, `stop`, `session-end`) —
        /// every already-installed settings file uses those.
        /// `roost_agent::canonical_hook_event` resolves them all.
        event: String,
    },
    /// The one hook entrypoint every supported agent invokes.
    ///
    /// Reads the agent's JSON event payload from stdin, takes the event
    /// name from the payload's own `hook_event_name` (there is no
    /// `--event` flag: one installed command string serves every event),
    /// dispatches state + notification ops to the running UI, and ALWAYS
    /// exits 0 with `{}` on stdout — Claude's and codex's
    /// `PermissionRequest` are decision hooks whose dialog waits on this
    /// process, and a hook that answers with anything else may be read
    /// as a block.
    ///
    /// An agent Roost has no adapter for drains stdin and answers `{}`
    /// like every other path, so a stale config never breaks a turn.
    AgentHook {
        /// `claude`, `grok`, `codex`, `cursor`, or `opencode`.
        agent: String,
    },
    /// Agent-hook install subcommands: wire Roost's hook entries into
    /// the supported agents' own config files, and take them out again.
    ///
    /// These never dial a UI — they read and write dotfiles — so they
    /// work with nothing running.
    #[command(subcommand)]
    Agent(agent_install::AgentCmd),
    /// Claude Code subcommands — `install` is a bare alias of `agent
    /// install claude` (plan 046 §3.5).
    #[command(subcommand)]
    Claude(ClaudeCmd),
    /// Headless host-session subcommands: start, stop, and inspect the
    /// `roost-session` daemon.
    ///
    /// A session is not a UI: it has its own socket, and it is
    /// deliberately unreachable through `--target` /
    /// `ROOST_BUNDLE_PROFILE` / auto-detect. These verbs address the
    /// session profile's socket directly; other ops reach a session only
    /// via an explicit `--socket`.
    #[command(subcommand)]
    Session(session::SessionCmd),
    /// Put this `roostctl` on PATH for terminals outside Roost (macOS):
    /// one symlink in /usr/local/bin or ~/.local/bin to the copy inside
    /// Roost.app. Never dials a UI.
    #[command(subcommand)]
    Cli(cli_link::CliCmd),
    /// Client-side saved-host subcommands: add, list, remove, connect,
    /// disconnect (host-sessions HS-2). Unlike `session`, these address the
    /// ordinary UI socket target — a saved host is UI state, not the
    /// session daemon's own workspace.
    #[command(subcommand)]
    Host(host::HostCmd),
    /// Call an op directly, by name: `roostctl rpc tab.list`,
    /// `roostctl rpc tab.write '{"tab_id":"4","data":"bHM="}'`. `params`
    /// is a JSON object literal, or `-` to read one from stdin; omitted
    /// ⇒ `{}`. Always prints the result as one JSON document, with or
    /// without `--json`; a failure goes through the same
    /// `roostctl: <code>: <message>` / `{"error":…}` envelope as every
    /// other verb, and an op this socket does not serve answers the
    /// server's own `unknown-op` verbatim.
    ///
    /// Bypasses the target policy [`MUTATING_TAB_VERBS`] enforces on the
    /// named verbs, and does not read `ROOST_TAB_ID`: the caller writes
    /// ids straight into `params`, so there is no `--tab` for this verb
    /// to resolve — and it is **not** a way around `--tab` for a verb
    /// that needs it; that verb stays the named one.
    Rpc {
        /// The op name, passed through verbatim (e.g. `tab.list`).
        op: String,
        /// The op's params as a JSON object, or `-` to read them from
        /// stdin. Omitted ⇒ `{}`.
        params: Option<String>,
    },
    /// The agent skill that teaches a coding agent to drive Roost with
    /// this CLI: `skill show` prints it, `skill install` installs it where
    /// agents look. Bare `skill` prints this help and exits 0. Needs no
    /// running Roost.
    #[command(allow_external_subcommands = true)]
    Skill {
        #[command(subcommand)]
        cmd: Option<SkillCmd>,
    },
    /// Print the wire's JSON Schema bundle: every op's params and
    /// result, every event's data, and the envelopes around them
    /// (`docs/reference/api/roost-ipc.schema.json`), byte for byte as
    /// generated from the serde types. Needs no running Roost. Always
    /// JSON — `--json` changes nothing, because the file already is the
    /// payload.
    Schema,
    /// Diagnose the Roost integration: target resolution, socket, UI
    /// identity, shell-integration contract, the selected tab's four
    /// agent axes, and the Claude hook install. Read-only — it reports
    /// and links, it never repairs. Exits 1 (`checks-failed`) if any
    /// check fails; the report is on stdout either way.
    Doctor {
        /// Inspect this tab instead of `$ROOST_TAB_ID` / the UI's active
        /// tab. A host tab (`h<host>.<id>`) is refused.
        //
        // Doctor reads the env var itself rather than through
        // [`named_tab`] like every other per-tab command: that turns an
        // unparseable value into exit 2 where doctor owes a diagnostic,
        // and erases the difference between "the user passed --tab" and
        // "the env named a tab".
        #[arg(long, value_parser = LocalTab)]
        tab: Option<i64>,
        /// Print the full per-check report instead of one line per
        /// section. Ignored by `--json`, which always carries everything.
        #[arg(short, long, default_value_t = false)]
        verbose: bool,
        /// When to color the text output. `auto` colors only a TTY, and
        /// honours `NO_COLOR` and `TERM=dumb`. Ignored by `--json`.
        #[arg(long, value_enum, default_value = "auto")]
        color: doctor::ColorMode,
    },
}

#[derive(Subcommand, Debug)]
enum SkillCmd {
    /// Print `SKILL.md`, byte for byte as `skill install` from this
    /// `roostctl` writes it, or one of its reference files by name. `--json` prints
    /// `{"topic","format":"markdown","content"}`, `topic` being `roost` for
    /// `SKILL.md` and the reference's name otherwise.
    Show {
        /// A reference file by its name without `.md`
        /// (`references/<name>.md`). Omitted, `SKILL.md`.
        reference: Option<String>,
    },
    /// Install the skill into `~/.agents/skills/roost/`, where Codex,
    /// Cursor, Antigravity and craze look, and link
    /// `~/.claude/skills/roost` (`$CLAUDE_CONFIG_DIR/skills/roost` when
    /// that is set) to it for Claude Code. Creates missing directories.
    /// Pass `--no-claude` to skip the link. Run the same command again
    /// after upgrading Roost to refresh the installed copy.
    ///
    /// Refuses (exit 1) to replace anything it did not install unless
    /// `--force` is given, and never replaces a destination that is the
    /// other one, or inside it. `--json` prints
    /// `{skill, version, scope, status, dir, link?, target?, files, note?}`,
    /// `status` being `installed`, `updated` or `unchanged`.
    Install(skill_install::Args),
    /// Say whether the skill is installed, which version wrote it, and
    /// whether it was edited or is outdated. Changes nothing, and exits 0
    /// whatever it finds.
    ///
    /// `--json` prints `{cli, version, scope, skills, update, remove}`.
    /// The one entry in `skills` has `skill`, `state` (`managed`,
    /// `missing` or `unmanaged`), `dir`, `link?` and, when managed,
    /// `installed_version`, `edited` (null when an older copy cannot tell)
    /// and `outdated`. `update` and `remove` are the commands to run, as
    /// arrays.
    Status(skill_install::status::StatusArgs),
    /// Remove the installed skill and the Claude Code link to it. Refuses
    /// (exit 1) a copy that was edited unless `--force` is given, and one
    /// that roostctl did not write always. Nothing to remove is a success.
    ///
    /// `--json` prints `{cli, version, scope, skills, note?}`, and the one
    /// entry in `skills` has `skill`, `status` (`removed` or `absent`),
    /// `dir` and `link?`.
    Uninstall(skill_install::status::UninstallArgs),
    #[command(external_subcommand)]
    Unknown(Vec<OsString>),
}

#[derive(Subcommand, Debug)]
enum ClaudeCmd {
    /// Alias of `roostctl agent install claude` (plan 046 §3.5). Kept as
    /// its own verb so the command existing scripts already run keeps
    /// working; it no longer writes
    /// `~/.config/roost/claude-settings.json` or prints a shell alias.
    Install,
}

#[derive(Subcommand, Debug)]
enum ProjectCmd {
    /// List all projects (without their tabs — `tab list` for that).
    List,
    /// Create a project. Empty `--name` defaults to "Untitled <n>".
    Create {
        /// The project's name.
        #[arg(long, default_value = "")]
        name: String,
        /// The project's working directory, where its tabs start.
        #[arg(long, default_value = "")]
        cwd: String,
    },
    /// Find the project with this exact name, or create it at `--cwd` —
    /// atomic on the server, so two callers racing the same name
    /// converge on one project (#221) rather than each creating their
    /// own. Never activates it. `--cwd` defaults to `$PWD`: the op needs
    /// a directory on the create path, and this verb always sends one
    /// rather than leaving it to the server's "caller already knows this
    /// project exists" omission.
    ///
    /// Always prints `{"project","created"}` — the wire result — with or
    /// without `--json`: `project create`/`rename`/`delete`/`reorder`
    /// print nothing without the flag, so there is no single human form
    /// this verb could match instead.
    Ensure {
        /// The project's exact name.
        #[arg(long)]
        name: String,
        /// Working directory to create the project at, if it doesn't
        /// already exist. Defaults to `$PWD`.
        #[arg(long)]
        cwd: Option<String>,
    },
    /// Rename a project.
    Rename {
        /// The project to rename.
        #[arg(long)]
        id: i64,
        /// Its new name.
        #[arg(long)]
        name: String,
    },
    /// Delete a project (cascade-deletes its tabs).
    Delete {
        /// The project to delete.
        #[arg(long)]
        id: i64,
    },
    /// Persist a new sidebar ordering. `--order` is a
    /// comma-separated list of project ids in the target display
    /// order. Any project not listed keeps its prior position;
    /// duplicates / unknown ids fail with `invalid-param`.
    Reorder {
        /// Project ids in the new display order, comma-separated.
        #[arg(long, value_delimiter = ',')]
        order: Vec<i64>,
    },
}

#[derive(Subcommand, Debug)]
enum TabCmd {
    /// Focus a tab. `--tab` takes a bare id, or the `h<host>.<id>`
    /// spelling to select (and attach) a connected host's tab. Needs
    /// `--tab` or `ROOST_TAB_ID`.
    Focus {
        /// The tab. Defaults to `$ROOST_TAB_ID`; exits 2 without either.
        #[arg(long)]
        tab: Option<String>,
    },
    /// Send local files to a tab: upload them to the tab's host and
    /// paste the host paths, or — for a local tab — paste the escaped
    /// local paths. The same route a file drop onto the tab takes.
    ///
    /// `--tab` is **required**: the no-flag fallback resolves the UI's
    /// local active tab, which is never the host tab a caller means.
    ///
    /// **Blocks** until the paste has been queued in the tab — up to
    /// the upload budget for large files — and prints nothing until
    /// then. Deliberate: there is no progress channel, and the pasted
    /// text is the only thing worth printing. Prints the pasted text;
    /// `--json` prints the whole result (uploads + skips).
    SendFile {
        /// The tab: a bare id, or `h<host>.<id>` for a connected host's
        /// tab. Never read from `$ROOST_TAB_ID`.
        #[arg(long)]
        tab: String,
        /// The files to send, at least one. Resolved in this command's
        /// own working directory.
        #[arg(required = true)]
        paths: Vec<PathBuf>,
    },
    /// List projects + their tabs. `--json` emits the machine-readable
    /// workspace snapshot (the `tab.list` result) instead of plain text.
    ///
    /// Carries `revision` exactly where the socket also serves the event
    /// stream it fences: a UI running its tabs in-process does, and a UI
    /// under `local-backend = session` does not, though its answer came
    /// from the local session.
    List,
    /// Set the tab's agent-lifecycle axis by claiming ownership as
    /// `manual` (plan 002 §3.7). This **supersedes a live agent's
    /// ownership** — if Claude (or another agent) currently owns the
    /// tab, its subsequent hook events are dropped until its next
    /// session start, because taking the wheel is what a manual
    /// override means.
    ///
    /// `--state none` additionally **releases** ownership rather than
    /// claiming an inactive one, so the tab falls through to
    /// shell-derived state. This is a behavior change from before plan
    /// 002: a tab with a live foreground process now shows `running`
    /// under `none`, not `none` unconditionally.
    SetState {
        /// `none` releases ownership (falls through to shell state —
        /// see above); `running`/`needs_input`/`idle` claim ownership
        /// with that lifecycle.
        #[arg(long, value_parser = ["none", "running", "needs_input", "idle"])]
        state: String,
        /// The tab: a bare id. Defaults to `$ROOST_TAB_ID`; exits 2 without
        /// either. A host tab (`h<host>.<id>`) is refused.
        #[arg(long, value_parser = LocalTab)]
        tab: Option<i64>,
    },
    /// Clear a tab's pending notification. Needs `--tab` or
    /// `ROOST_TAB_ID`.
    ClearNotification {
        /// The tab: a bare id. Defaults to `$ROOST_TAB_ID`; exits 2 without
        /// either. A host tab (`h<host>.<id>`) is refused.
        #[arg(long, value_parser = LocalTab)]
        tab: Option<i64>,
    },
    /// Open a new tab in the given project. `--cwd` defaults to
    /// the project's cwd; `--cols / --rows` default to 80x24 (the
    /// UI re-quantizes to its cell grid on first attach). Prints
    /// the new tab id on stdout.
    ///
    /// A command to run in the tab can be given after `--`
    /// (e.g. `roostctl tab open --project-id 1 -- htop`). Without a
    /// command the tab opens the default shell. By default the tab
    /// closes when the command exits (hold=false); `--hold` keeps it
    /// open by dropping to an interactive shell afterward. The command
    /// runs as given, with Roost's environment; `--shell` runs it through
    /// your interactive `$SHELL` instead, so what your startup files set
    /// up (`PATH` above all) is there.
    Open {
        /// The project to open the tab in.
        #[arg(long)]
        project_id: i64,
        /// The tab's working directory. Empty ⇒ the project's cwd.
        #[arg(long, default_value = "")]
        cwd: String,
        /// Columns to start the PTY at, until the UI sizes it to its grid.
        #[arg(long, default_value_t = 80)]
        cols: u32,
        /// Rows to start the PTY at, until the UI sizes it to its grid.
        #[arg(long, default_value_t = 24)]
        rows: u32,
        /// The new tab's title.
        #[arg(long, default_value = "roostctl")]
        title: String,
        /// Place the new tab immediately after this tab (same project).
        /// Omitted ⇒ appended at the end.
        #[arg(long)]
        after_tab: Option<i64>,
        /// Focus (activate) the new tab after opening it.
        #[arg(long, default_value_t = false)]
        focus: bool,
        /// Open the tab without selecting it: the user's selection stays
        /// where it was. A server that predates the field refuses it
        /// with `unknown-field`.
        #[arg(long, default_value_t = false, conflicts_with = "focus")]
        no_activate: bool,
        /// Keep the tab open after the command exits, dropping to an
        /// interactive shell (mirrors `command = … hold=true`). Only
        /// meaningful with a command after `--`.
        #[arg(long, default_value_t = false)]
        hold: bool,
        /// Run the command through your interactive `$SHELL` (sh, bash,
        /// zsh, dash, ksh or fish), so it finds what your shell's startup
        /// files put on `PATH`. Without `--hold` the command replaces the
        /// shell. Needs a command after `--`.
        #[arg(long, default_value_t = false)]
        shell: bool,
        /// Start the new tab where this tab's working directory is,
        /// when the server can resolve one (see `ipc.md`'s `tab.open`).
        /// Omitted ⇒ the key is absent on the wire, not `null`. A host
        /// tab (`h<host>.<id>`) is refused: `cwd_from_tab` never crosses
        /// a host. A server that predates the field refuses it with
        /// `unknown-field`, same as `--no-activate`.
        #[arg(long, value_parser = LocalTab, conflicts_with = "here")]
        cwd_from_tab: Option<i64>,
        /// `--cwd-from-tab $ROOST_TAB_ID`: start where the calling tab
        /// already is. Only accepted with no explicit `--socket` or
        /// `--target` naming another target — `$ROOST_TAB_ID` is only
        /// this call's own id space then, inside a local session tab
        /// included, where the call still reaches the window that owns
        /// it (plan 072 D3). Anything else exits 2.
        #[arg(long, default_value_t = false, conflicts_with = "cwd_from_tab")]
        here: bool,
        /// Command + args to run in the tab, after `--`. Empty ⇒ the
        /// default shell.
        #[arg(last = true)]
        argv: Vec<String>,
    },
    /// Close a tab. The UI closes the PTY (if live) and emits
    /// `tab.closed`. Needs `--tab` or `ROOST_TAB_ID`.
    Close {
        /// The tab: a bare id. Defaults to `$ROOST_TAB_ID`; exits 2 without
        /// either. A host tab (`h<host>.<id>`) is refused.
        #[arg(long, value_parser = LocalTab)]
        tab: Option<i64>,
    },
    /// Write bytes into a tab's PTY without attaching a
    /// streaming consumer. The tab must already have a live PTY
    /// (i.e. a UI must have spawned the shell) — errors with
    /// `not-found` otherwise. `--bytes` is treated as a
    /// Rust-style escaped string (`\n`, `\r`, `\t`, `\x1b`, etc.)
    /// unless `--raw` is set. For binary fidelity (arbitrary
    /// bytes, not UTF-8) use `--bytes-base64` instead. Needs `--tab` or
    /// `ROOST_TAB_ID`.
    Send {
        /// The tab: a bare id. Defaults to `$ROOST_TAB_ID`; exits 2 without
        /// either. A host tab (`h<host>.<id>`) is refused.
        #[arg(long, value_parser = LocalTab)]
        tab: Option<i64>,
        /// The bytes to write, with Rust-style escapes (`\n`, `\r`, `\t`,
        /// `\x1b`) decoded unless `--raw` is given.
        #[arg(
            long,
            conflicts_with = "bytes_base64",
            required_unless_present = "bytes_base64"
        )]
        bytes: Option<String>,
        /// Base64-encoded payload. Mutually exclusive with
        /// `--bytes`. Unblocks raw-byte transfers that the
        /// escape-decoding `--bytes` form can't represent
        /// safely.
        #[arg(long, conflicts_with = "bytes")]
        bytes_base64: Option<String>,
        /// Write `--bytes` exactly as given, decoding no escapes.
        #[arg(long, default_value_t = false)]
        raw: bool,
    },
    /// Resize a tab's PTY. Same constraints as `tab send` —
    /// needs an existing live PTY, and `--tab` or `ROOST_TAB_ID`.
    Resize {
        /// The tab: a bare id. Defaults to `$ROOST_TAB_ID`; exits 2 without
        /// either. A host tab (`h<host>.<id>`) is refused.
        #[arg(long, value_parser = LocalTab)]
        tab: Option<i64>,
        /// The new width, in columns.
        #[arg(long)]
        cols: u32,
        /// The new height, in rows.
        #[arg(long)]
        rows: u32,
    },
    /// Dump the tab's terminal viewport as text — one line per visible
    /// row, for content assertions in automated tests. Prints the rows
    /// to stdout; `--json` emits the full result (dims + cursor + rows).
    /// `--tab` takes a bare id or, against the UI socket, the
    /// `h<host>.<id>` spelling of an attached host tab's client-side
    /// terminal (host-sessions §3.4).
    Dump {
        /// The tab. Defaults to `$ROOST_TAB_ID`, then the UI's active tab.
        #[arg(long)]
        tab: Option<String>,
        /// History rows above the viewport to include. Printed before
        /// the viewport rows with no separator, so `| grep` keeps
        /// working over the larger window. Server-side clamped, so
        /// this is passed through unvalidated; `0` (the default) omits
        /// the field entirely, keeping the request byte-identical to
        /// before this flag existed.
        #[arg(long, default_value_t = 0)]
        scrollback: u32,
    },
    /// Make this window the size owner of a host tab: the session resizes
    /// it to the window's grid, the way typing into it would. Prints the
    /// grid the tab now has; an in-process tab, which always follows the
    /// window, prints its own. Asked of the UI, never of a
    /// session socket: the window's own client is the one that takes.
    /// Needs `--tab` or `ROOST_TAB_ID`.
    TakeSize {
        /// The tab: a bare id or `h<host>.<id>`. Defaults to
        /// `$ROOST_TAB_ID`; exits 2 without either.
        #[arg(long)]
        tab: Option<String>,
    },
    /// Print how much memory the tab's terminal holds, as libghostty
    /// measures it — one line for the tab's authoritative terminal, and
    /// a `mirror` line for a host tab the window holds a copy of.
    /// `--json` emits the full result. `--tab` takes what `tab dump`'s
    /// does.
    Memory {
        /// The tab. Defaults to `$ROOST_TAB_ID`, then the UI's active tab.
        #[arg(long)]
        tab: Option<String>,
    },
    /// Persist a new tab ordering within a project. `--order`
    /// is a comma-separated list of tab ids in the target
    /// display order. Tabs not listed keep their prior
    /// position; duplicates / cross-project ids fail
    /// `invalid-param`.
    Reorder {
        /// The project whose tabs are reordered.
        #[arg(long)]
        project_id: i64,
        /// Tab ids in the new display order, comma-separated.
        #[arg(long, value_delimiter = ',')]
        order: Vec<i64>,
    },
    /// Submit a prompt to the agent in a tab and wait for the turn it
    /// starts: `tab.write` the text, `tab.write` Enter, then follow the
    /// tab's event stream until it settles (plan 067 §3.8). The
    /// race-free form of `tab send` followed by `wait`. Needs `--tab` or
    /// `ROOST_TAB_ID`.
    ///
    /// The Enter follows the text 200 ms later, so an agent busy for a
    /// moment does not read the two as one paste; if a `stalled` prompt's
    /// text still sits in the input box, send Enter alone to that tab
    /// with `tab send --tab <id> --bytes '\r'` rather than prompting
    /// again.
    ///
    /// A prompt is at most 32 KiB, and CRLF is read as LF. One line is
    /// typed as-is. A prompt with a line break is pasted when the tab's
    /// program has bracketed paste on, read with a `tab.dump` just before
    /// the write; that read is best-effort, as the program can change the
    /// mode in between, and a refused read ends the verb with nothing
    /// written. It is typed raw when the mode is off or the server
    /// predates the field, where a program that reads a line feed as
    /// Enter submits at the first line. The Enter is never inside the
    /// paste.
    ///
    /// The stream is subscribed and fenced **before** the writes, and
    /// both writes go on the connection that subscription checked the
    /// identity of — so a turn that starts and ends quickly cannot slip
    /// between the prompt and the wait, and neither can a restart.
    ///
    /// Two caveats worth knowing. **The gate is temporal, not causal**:
    /// it asks whether the tab reached `running` after the fence, not
    /// whether this prompt is what took it there, so an unrelated turn
    /// starting in the window satisfies it. And a tab that was
    /// **already running** when the stream was fenced has no start left
    /// to catch: the writes still go through, the gate is skipped, and
    /// `started_after_ms` is `null`.
    ///
    /// Writes nothing and exits 1 `blocked` when the snapshot taken before
    /// the first write shows the tab waiting on a person (a permission,
    /// trust or question block) or at a password prompt; `--force` writes
    /// anyway. Best-effort: a dialog that appears after that snapshot is
    /// not caught. And `waiting` stays until something reports otherwise,
    /// so a tab can read it with no dialog on screen (after `tab
    /// set-state --state needs_input`, or an agent without status records
    /// whose dialog was dismissed): `tab dump` shows which, and `--force`
    /// is the answer then.
    ///
    /// Exits 4 `stalled` when the tab reaches no `running` within
    /// `--activity-timeout`, 4 `timeout` when `--timeout` runs out, 1
    /// `closed` when the tab goes away after the prompt's text was
    /// written (a `not-found` means nothing was), and 1 `unsupported`
    /// against a Roost that serves no event stream — there is no polling
    /// fallback.
    ///
    /// Prints `{"tab_id","started_after_ms","settled":{"state"},"after_ms"}`
    /// under `--json`, and one line with the same facts without it. Both
    /// durations are measured from the Enter write.
    Prompt(prompt::Args),
    /// Report an agent-hook event straight to `tab.agent_report` — for
    /// an agent with no adapter yet (`agent-hook`), or a script driving
    /// the op by hand. A thin wrapper: flags map one-to-one onto
    /// `TabAgentReportParams` (plan 067 §3.7). Needs `--tab` or
    /// `ROOST_TAB_ID`.
    ///
    /// Exactly one of `--claim` / `--preserve` / `--release` is
    /// required — there is no default ownership intent.
    ///
    /// Exit 0 either way: the op succeeded and the ownership answer
    /// (`accepted: true`/`false`) is data for the caller, not a
    /// failure. A server refusal (a bad param, an unknown tab) exits 1
    /// with the server's own code, same as every other verb.
    Report {
        /// The tab: a bare id. Defaults to `$ROOST_TAB_ID`; exits 2 without
        /// either. A host tab (`h<host>.<id>`) is refused.
        #[arg(long, value_parser = LocalTab)]
        tab: Option<i64>,
        /// Ownership identity, half one: who is reporting. Refused when
        /// it names a source a Roost agent adapter already owns, or
        /// `manual`/`legacy`.
        #[arg(long)]
        source: String,
        /// Ownership identity, half two. Required on the command line;
        /// pass an empty string for a source with no session concept.
        #[arg(long)]
        session_id: String,
        /// Take ownership as `source`/`session_id`, superseding any
        /// current owner.
        #[arg(long, conflicts_with_all = ["preserve", "release"])]
        claim: bool,
        /// Report an event without changing ownership.
        #[arg(long, conflicts_with_all = ["claim", "release"])]
        preserve: bool,
        /// Give up ownership. Forces the returned `agent_lifecycle` to
        /// `inactive` regardless of `--lifecycle`.
        #[arg(long, conflicts_with_all = ["claim", "preserve"])]
        release: bool,
        /// Omitted means "leave the tab's lifecycle unchanged".
        #[arg(long, value_parser = ["inactive", "working", "waiting", "finished", "failed"])]
        lifecycle: Option<String>,
        /// Guard: `--lifecycle` and `--attention set` apply only if the
        /// tab's *current* lifecycle is one of these. Repeatable;
        /// omitted means unconditional.
        #[arg(long = "if", value_parser = ["inactive", "working", "waiting", "finished", "failed"])]
        lifecycle_if: Vec<String>,
        /// `set` raises the tab's attention banner (and needs `--title`
        /// and `--body`), `clear` takes it down, `preserve` leaves it.
        #[arg(long, value_parser = ["set", "clear", "preserve"], default_value = "preserve")]
        attention: String,
        /// The attention banner's severity.
        #[arg(long, value_parser = ["info", "warn", "error"], default_value = "info")]
        severity: String,
        /// Required (non-empty) when `--attention set`.
        #[arg(long, default_value = "")]
        title: String,
        /// Required (non-empty) when `--attention set`.
        #[arg(long, default_value = "")]
        body: String,
        /// Free-form reason for the report, recorded on the owner.
        #[arg(long, default_value = "")]
        detail: String,
        /// `KEY=VALUE`, repeatable. An empty key, a value with no `=`,
        /// or a key repeated across flags is `usage`.
        #[arg(long)]
        metadata: Vec<String>,
    },
}

/// `roostctl palette …` — drive the command-palette overlay. Each
/// subcommand prints the resulting palette state (a `>` marks the
/// highlighted row); `--json` emits the structured result.
#[derive(Subcommand, Debug)]
enum PaletteCmd {
    /// Open a palette root frame and print its rows.
    Open {
        /// Which frame to open: `commands` (default), `launcher`,
        /// `custom`, or `agents`.
        #[arg(long, default_value = "commands")]
        kind: String,
    },
    /// Print the current palette state (open?, frame, query, rows).
    State,
    /// Set the current frame's filter (as if typed), print the result.
    Query {
        /// The filter text.
        query: String,
    },
    /// Activate the row with this item id — the same dispatch as its
    /// keybind. Errors `not-found` if no palette is open or no row
    /// matches.
    Activate {
        /// The item id (a KeybindAction id like `new_tab`, or a sub-frame
        /// row id like a theme name).
        id: String,
    },
    /// Dismiss any open palette.
    Dismiss,
    /// Present a caller-supplied list and block until the user picks a
    /// row or dismisses, then print the chosen id (nothing on dismiss).
    /// Items come from `--items <json>` or stdin: a JSON array
    /// `[{"id","title","subtitle?"}]` or an object `{"items":[…]}`.
    Present {
        /// Title/placeholder shown in the search field.
        #[arg(long, default_value = "")]
        title: String,
        /// Overrides `--title` for the field placeholder when set.
        #[arg(long, default_value = "")]
        placeholder: String,
        /// The items JSON. When omitted, read from stdin (dmenu-style).
        #[arg(long)]
        items: Option<String>,
    },
}

#[tokio::main]
async fn main() {
    // Diagnostics to stderr, because stdout is this binary's *data*
    // channel: `--json` on any verb, `tab dump`, and the hook payloads
    // are all decoded by something. The config parser warns about a key
    // it cannot read, and since plan 064 the retired `agent-hooks =
    // auto` spelling is one of those — so on stdout that warning would
    // land in front of the JSON a script decodes from `agent ensure`.
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "warn".into()),
        )
        .with_writer(std::io::stderr)
        .init();

    let argv: Vec<OsString> = std::env::args_os().collect();
    let args = match Args::try_parse_from(&argv) {
        Ok(args) => args,
        Err(error) => std::process::exit(refuse_command_line(&error, &argv)),
    };
    let json = args.json;
    let tab_env = std::env::var("ROOST_TAB_ID").ok();
    // `$PWD` as `open` / `project ensure` default `--cwd` to. Falls back to
    // the process's own working directory when the shell variable is
    // unset (a non-interactive launcher, say) — resolved once here, never
    // inside `run`, so a test can inject an arbitrary string without a
    // real directory or a process-wide `chdir` to back it.
    let cwd_env = std::env::var("PWD").ok().or_else(|| {
        std::env::current_dir()
            .ok()
            .map(|p| p.display().to_string())
    });
    let environment = Environment::from_process();
    let code = match run(args, tab_env.as_deref(), cwd_env.as_deref(), &environment)
        .await
        .and_then(stdout::finish)
    {
        Ok(code) => code,
        Err(error) => report(&error, json),
    };
    std::process::exit(code);
}

/// Write a failure to stderr and hand back its exit code. Fallible for
/// the reason [`hook_answer`] is: `eprintln!` panics on a closed stderr,
/// which would trade this exit code for 101.
fn report(error: &CliError, json: bool) -> i32 {
    let _ = std::io::stderr()
        .lock()
        .write_all(error.render(json).as_bytes());
    error.exit_code()
}

/// A command line clap would not accept, rendered like every other
/// failure. `--help` and `--version` are not failures and still print to
/// stdout; a missing subcommand prints clap's help unchanged, because
/// that help is the usage text. `skill` never gets here without one: its
/// subcommand is optional, because the `cli-skills` convention every
/// agent CLI of this kind follows has a bare `skill` print help and exit
/// 0 ([`run_skill`]).
fn refuse_command_line(error: &clap::Error, argv: &[OsString]) -> i32 {
    use clap::error::ErrorKind;
    if matches!(
        error.kind(),
        ErrorKind::DisplayHelp | ErrorKind::DisplayVersion
    ) {
        error.exit();
    }
    let usage = CliError::from_clap(error);
    let json = asks_for_json(argv);
    if !json && error.kind() == ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand {
        let _ = error.print();
        return usage.exit_code();
    }
    report(&usage, json)
}

/// Whether argv carries `--json` — read off the raw words because a
/// command line clap refused has no parsed flag to ask. Stops at `--`:
/// every word past it belongs to the command `tab open` runs.
fn asks_for_json(argv: &[OsString]) -> bool {
    argv.iter()
        .skip(1)
        .map(|arg| arg.to_str())
        .take_while(|arg| *arg != Some("--"))
        .any(|arg| arg == Some("--json"))
}

/// Every verb, after parsing: its exit code, or its failure for `main`
/// to render.
///
/// `tab_env` is `ROOST_TAB_ID`, `cwd_env` is `$PWD` (falling back to the
/// process cwd), and `environment` what target selection reads, all as
/// `main` read them — parameters so the target policy and `open`/`project
/// ensure`'s `--cwd` default are tested without writing to the process
/// environment every other test in this binary reads.
async fn run(
    args: Args,
    tab_env: Option<&str>,
    cwd_env: Option<&str>,
    environment: &Environment,
) -> Result<i32, CliError> {
    let json = args.json;
    let selector = selector(&args);
    match args.command {
        // Both hook verbs are fire-and-forget — any failure path must
        // exit 0 with `{}` on stdout, written fallibly: Rust ignores
        // SIGPIPE, so a `println!` into a pipe whose reader has gone
        // would panic with 101 and no JSON at all, which a decision hook
        // may read as a block. They never reach [`UiSocket`], so an
        // offline UI doesn't make the hook itself fail, and they ignore
        // `--json`: `{}` is already the only answer they give.
        //
        // Each drains stdin before anything else: the agent is writing
        // into that pipe right now, and an early return that left it
        // unread would hand it an EPIPE from a hook that is supposed to
        // be invisible. They stay on whatever socket the tab named even
        // inside a local session tab ([`window`]): a hook has to report
        // with the window closed.
        //
        // `claude-hook EVENT` is the alias `agent-hook claude` grew out
        // of: it takes its event from argv instead of the payload, which
        // is what every already-installed `claude-settings.json` writes.
        Cmd::ClaudeHook { event } => {
            let stdin = drain_stdin();
            run_claude_hook(&event, &selector, &environment.target, tab_env, &stdin).await;
            hook_answer();
            Ok(0)
        }
        Cmd::AgentHook { agent } => {
            let stdin = drain_stdin();
            run_agent_hook(&agent, &selector, &environment.target, tab_env, &stdin).await;
            hook_answer();
            Ok(0)
        }
        // The `agent` verbs write dotfiles and never dial a UI — wiring
        // an agent has to work with nothing running, which is exactly
        // when a user reaches for it. The one shape `dials_the_ui` names
        // is served over the UI socket instead.
        Cmd::Agent(cmd) if !agent_install::dials_the_ui(&cmd) => agent_install::run(&cmd, json),
        // `claude install` doesn't dial the UI either — it is a bare
        // alias of `agent install claude`, which only reads and writes
        // dotfiles.
        Cmd::Claude(ClaudeCmd::Install) => claude_install(json),
        // An agent reads the skill to learn how to find a Roost, so it
        // must print, and install, with none running.
        Cmd::Skill { cmd } => run_skill(cmd, json),
        // Same reasoning as `skill`: a schema consumer reads the
        // contract to learn how to talk to a Roost, so it must print
        // with none running, and it never dials a socket.
        Cmd::Schema => write_schema(&mut std::io::stdout().lock()),
        // `session start|stop|status` address the session profile's own
        // socket directly and never go through `selector` (unlike a
        // generic op, which can now also reach a session via
        // `--target session` — #475). `start` has to work with nothing
        // listening at all, which a target-selector dial cannot promise.
        Cmd::Session(cmd) => session::run(&cmd, json).await,
        // The link is a file next to `PATH`, not UI state: it has to work
        // with nothing running.
        Cmd::Cli(cmd) => cli_link::run(cmd, json),
        // doctor exists to report "no UI is running", so it must not
        // dial through [`UiSocket`], which fails on exactly that
        // condition before the verb's own code runs.
        Cmd::Doctor {
            tab,
            verbose,
            color,
        } => run_doctor(&selector, environment, tab, json, verbose, color).await,
        command => {
            let follows_window = follows_window(&command);
            run_on_ui(
                command,
                &mut UiSocket::new(&selector, environment, follows_window),
                tab_env,
                cwd_env,
                json,
            )
            .await
        }
    }
}

/// Whether a verb run inside a local session tab goes to the window that
/// owns the session ([`window`]).
///
/// The stream verbs stay: each subscribes to the session's own stream,
/// which the window would only point it back at, and on the session they
/// keep working with the window closed. The hooks and `session …` never
/// reach [`UiSocket`] at all.
fn follows_window(command: &Cmd) -> bool {
    !matches!(
        command,
        Cmd::Events { .. } | Cmd::Wait(_) | Cmd::Tab(TabCmd::Prompt(_))
    )
}

async fn run_doctor(
    selector: &TargetSelector,
    environment: &Environment,
    tab: Option<i64>,
    json: bool,
    verbose: bool,
    color: doctor::ColorMode,
) -> Result<i32, CliError> {
    // The three impure probes live here, in the thin I/O layer;
    // `color_enabled` itself stays pure so its precedence is
    // table-testable.
    let no_color = std::env::var("NO_COLOR").ok();
    let term = std::env::var("TERM").ok();
    let style = doctor::Style {
        color: doctor::color_enabled(
            color,
            std::io::stdout().is_terminal(),
            no_color.as_deref(),
            term.as_deref(),
        ),
    };
    let report = doctor::evaluate(&doctor::collect(selector, environment, tab).await);
    let rendered = doctor::render(&report, json, style, verbose).map_err(CliError::failed)?;
    stdout::write(rendered.as_bytes());
    report.verdict()
}

/// The UI socket a verb talks to, dialled the first time the verb asks
/// for it — so a verb that refuses its own arguments has dialled nothing.
struct UiSocket<'a> {
    selector: &'a TargetSelector,
    environment: &'a Environment,
    /// [`follows_window`] of the verb this serves.
    follows_window: bool,
    client: Option<IpcClient>,
    path: PathBuf,
}

impl<'a> UiSocket<'a> {
    fn new(
        selector: &'a TargetSelector,
        environment: &'a Environment,
        follows_window: bool,
    ) -> Self {
        Self {
            selector,
            environment,
            follows_window,
            client: None,
            path: PathBuf::new(),
        }
    }

    async fn client(&mut self) -> Result<&mut IpcClient, CliError> {
        let client = match self.client.take() {
            Some(client) => client,
            None => {
                let target =
                    window::route(self.selector, self.environment, self.follows_window).await?;
                let client = dial(&target.socket_path).await?;
                self.path = target.socket_path;
                client
            }
        };
        Ok(self.client.insert(client))
    }

    /// The socket [`Self::client`] dialled; empty before it has.
    fn socket_path(&self) -> &Path {
        &self.path
    }

    /// Hang up, so the next [`Self::client`] resolves and dials afresh.
    fn redial(&mut self) {
        self.client = None;
    }

    async fn call<P: Serialize, R: DeserializeOwned>(
        &mut self,
        op: &str,
        params: P,
    ) -> Result<R, CliError> {
        Ok(self.client().await?.call(op, params).await?)
    }

    /// A verb that prints nothing on success: under `--json`, the op's reply.
    async fn ack<P: Serialize>(&mut self, op: &str, params: P, json: bool) -> Result<(), CliError> {
        let reply: serde_json::Value = self.call(op, params).await?;
        if json {
            print_json(&reply)?;
        }
        Ok(())
    }
}

/// `tab.open` with this roostctl stated as the tab's opener (plan 085
/// D7), the one way `tab open` and `open` send it, to whatever kind of
/// UI the ladder resolved. A server that refuses the fields by name — a
/// session from before them — is asked once more without; any other
/// refusal is the answer.
async fn open_tab(
    ui: &mut UiSocket<'_>,
    mut params: TabOpenParams,
) -> Result<TabOpenResult, CliError> {
    ui.environment.opener.state(&mut params);
    match ui.client().await?.call(ops::TAB_OPEN, &params).await {
        Err(roost_ipc::ClientError::Server { code, message })
            if opener::refuses_opener_fields(&code, &message) =>
        {
            tracing::debug!(%message, "the server refuses the opener fields; asking again");
            params.env = None;
            params.origin = None;
            Ok(ui.client().await?.call(ops::TAB_OPEN, &params).await?)
        }
        reply => Ok(reply?),
    }
}

/// The verbs served over the UI socket.
async fn run_on_ui(
    command: Cmd,
    ui: &mut UiSocket<'_>,
    tab_env: Option<&str>,
    cwd_env: Option<&str>,
    json: bool,
) -> Result<i32, CliError> {
    match command {
        Cmd::Notify { title, body, tab } => {
            let tab_id = require_tab("notify", tab, tab_env)?;
            ui.ack(
                ops::NOTIFICATION_CREATE,
                NotificationCreateParams {
                    tab_id,
                    title,
                    body,
                },
                json,
            )
            .await?;
        }
        Cmd::SetTitle { title, tab } => {
            let tab_id = require_tab("set-title", tab, tab_env)?;
            ui.ack(
                ops::TAB_SET_TITLE,
                TabSetTitleParams { tab_id, title },
                json,
            )
            .await?;
        }
        Cmd::Identify => {
            let resp = identify(ui.client().await?).await?;
            if json {
                print_json(&resp)?;
            } else {
                outln!(
                    "socket={}\npid={}\nactive_project={}\nactive_tab={}\nui_version={}\nproto_version={}\napp_id={}",
                    resp.socket_path,
                    resp.pid,
                    resp.active_project_id,
                    resp.active_tab_id,
                    resp.ui_version,
                    resp.protocol_version,
                    resp.app_id
                );
            }
        }
        Cmd::Wait(args) => return wait::run(ui, &args, tab_env, json).await,
        Cmd::Events { tab } => return events::run(ui, tab).await,
        Cmd::Tab(TabCmd::Focus { tab }) => {
            let tab_id = require_tab(
                "tab focus",
                tab.as_deref().map(parse_tab_flag).transpose()?,
                tab_env,
            )?;
            ui.ack(ops::TAB_FOCUS, TabFocusParams { tab_id }, json)
                .await?;
        }
        Cmd::Tab(TabCmd::List) => {
            let resp = list_tabs(ui.client().await?).await?;
            if json {
                print_json(&resp)?;
            } else {
                for project in resp.projects {
                    outln!("project {} — {}", project.id, project.name);
                    for tab in project.tabs {
                        outln!(
                            "  tab {} [{}] {} cwd={}",
                            tab.id,
                            format_state(tab.state),
                            tab.title,
                            tab.cwd
                        );
                    }
                }
            }
        }
        Cmd::Tab(TabCmd::SetState { state, tab }) => {
            let tab_id = require_tab("tab set-state", tab, tab_env)?;
            let state = parse_state(&state)?;
            ui.ack(
                ops::TAB_SET_STATE,
                TabSetStateParams { tab_id, state },
                json,
            )
            .await?;
        }
        Cmd::Tab(TabCmd::ClearNotification { tab }) => {
            let tab_id = require_tab("tab clear-notification", tab, tab_env)?;
            ui.ack(
                ops::TAB_CLEAR_NOTIFICATION,
                // No `generation`: a person at a CLI is answering the
                // tab, not one raise on it.
                TabClearNotificationParams {
                    tab_id,
                    generation: None,
                },
                json,
            )
            .await?;
        }
        Cmd::Project(ProjectCmd::List) => {
            let resp = list_tabs(ui.client().await?).await?;
            if json {
                print_json(&resp)?;
            } else {
                for p in resp.projects {
                    outln!(
                        "project {} — {}  cwd={}  tabs={}",
                        p.id,
                        p.name,
                        p.cwd,
                        p.tabs.len()
                    );
                }
            }
        }
        Cmd::Project(ProjectCmd::Create { name, cwd }) => {
            let resp: ProjectCreateResult = ui
                .call(ops::PROJECT_CREATE, ProjectCreateParams { name, cwd })
                .await?;
            if json {
                print_json(&resp)?;
            } else {
                outln!(
                    "created project {} — {}",
                    resp.project.id,
                    resp.project.name
                );
            }
        }
        Cmd::Project(ProjectCmd::Ensure { name, cwd }) => {
            let cwd = resolve_cwd(cwd, cwd_env)?;
            let resp: ProjectEnsureResult = ui
                .call(
                    ops::PROJECT_ENSURE,
                    ProjectEnsureParams {
                        name,
                        cwd: Some(cwd),
                    },
                )
                .await?;
            // Always the wire result, `--json` or not: `create` is the
            // only other `project` verb with a one-line human form, and
            // `rename`/`delete`/`reorder` print nothing without the
            // flag, so there is no single convention this could join
            // instead of just always answering in JSON.
            print_json(&resp)?;
        }
        Cmd::Project(ProjectCmd::Rename { id, name }) => {
            ui.ack(
                ops::PROJECT_RENAME,
                ProjectRenameParams {
                    project_id: id,
                    name,
                },
                json,
            )
            .await?;
        }
        Cmd::Project(ProjectCmd::Delete { id }) => {
            ui.ack(
                ops::PROJECT_DELETE,
                ProjectDeleteParams { project_id: id },
                json,
            )
            .await?;
        }
        Cmd::Project(ProjectCmd::Reorder { order }) => {
            ui.ack(
                ops::PROJECT_REORDER,
                ProjectReorderParams {
                    // The CLI's ids are numbers; the host-qualified
                    // wire form is reachable through the op, not
                    // through this verb (plan 044 §4).
                    project_ids: order.into_iter().map(WireProjectRef::Local).collect(),
                },
                json,
            )
            .await?;
        }
        Cmd::Tab(TabCmd::Open {
            project_id,
            cwd,
            cols,
            rows,
            title,
            after_tab,
            focus,
            no_activate,
            hold,
            shell,
            cwd_from_tab,
            here,
            argv,
        }) => {
            let argv = wrapped_argv(argv, hold, shell)?;
            // `--here` before anything is dialled, same as a mutating
            // verb's `--tab`/`ROOST_TAB_ID` refusal: it is a pure check
            // over the target selector and the process environment.
            let cwd_from_tab = if here {
                Some(here_tab(ui, tab_env).await?)
            } else {
                cwd_from_tab
            };
            let resp = open_tab(
                ui,
                TabOpenParams {
                    project_id,
                    cwd,
                    argv,
                    cols,
                    rows,
                    title,
                    activate: no_activate.then_some(false),
                    cwd_from_tab,
                    env: None,
                    origin: None,
                },
            )
            .await?;
            let client = ui.client().await?;
            let new_id = resp.tab.id;
            // `--after-tab`: place the new tab right after that one via a
            // reorder over the project's current order.
            if let Some(after) = after_tab {
                let snapshot = list_tabs(client).await?;
                if let Some(project) = snapshot.projects.iter().find(|p| p.id == project_id) {
                    let ids: Vec<i64> = project.tabs.iter().map(|t| t.id).collect();
                    client
                        .call::<_, serde_json::Value>(
                            ops::TAB_REORDER,
                            TabReorderParams {
                                project_id: WireProjectRef::Local(project_id),
                                tab_ids: order_with_after(&ids, new_id, after)
                                    .into_iter()
                                    .map(WireTabRef::Local)
                                    .collect(),
                            },
                        )
                        .await?;
                }
            }
            if focus {
                client
                    .call::<_, serde_json::Value>(
                        ops::TAB_FOCUS,
                        TabFocusParams {
                            tab_id: WireTabRef::Local(new_id),
                        },
                    )
                    .await?;
            }
            if json {
                print_json(&resp)?;
            } else {
                // Print just the new tab id (matches the documented
                // contract; script-friendly for `id=$(roostctl tab open …)`).
                outln!("{new_id}");
            }
        }
        Cmd::Open {
            project,
            cwd,
            title,
            focus,
            no_activate,
            hold,
            shell,
            argv,
        } => {
            let argv = wrapped_argv(argv, hold, shell)?;
            let identity = identify(ui.client().await?).await?;
            if identity.local_backend_switch.is_some() {
                return Err(CliError::Server {
                    code: roost_ipc::codes::BUSY.into(),
                    message: roost_ipc::local_route::SWITCH_BUSY_MESSAGE.into(),
                });
            }
            let cwd = resolve_cwd(cwd, cwd_env)?;
            let ensured: ProjectEnsureResult = ui
                .call(
                    ops::PROJECT_ENSURE,
                    ProjectEnsureParams {
                        name: project,
                        cwd: Some(cwd.clone()),
                    },
                )
                .await?;
            let opened = open_tab(
                ui,
                TabOpenParams {
                    project_id: ensured.project.id,
                    cwd,
                    argv,
                    cols: 80,
                    rows: 24,
                    title,
                    activate: no_activate.then_some(false),
                    cwd_from_tab: None,
                    env: None,
                    origin: None,
                },
            )
            .await?;
            let client = ui.client().await?;
            if focus {
                client
                    .call::<_, serde_json::Value>(
                        ops::TAB_FOCUS,
                        TabFocusParams {
                            tab_id: WireTabRef::Local(opened.tab.id),
                        },
                    )
                    .await?;
            }
            // Always JSON, `--json` or not — an agent verb, not a
            // human-typed one.
            print_json(&serde_json::json!({
                "project": ensured.project,
                "tab": opened.tab,
                "created": ensured.created,
            }))?;
        }
        Cmd::Tab(TabCmd::Close { tab }) => {
            let tab_id = require_tab("tab close", tab, tab_env)?;
            ui.ack(ops::TAB_CLOSE, TabCloseParams { tab_id }, json)
                .await?;
        }
        Cmd::Tab(TabCmd::Send {
            tab,
            bytes,
            bytes_base64,
            raw,
        }) => {
            let tab_id = require_tab("tab send", tab, tab_env)?;
            let data = if let Some(b64) = bytes_base64 {
                BASE64_STANDARD
                    .decode(b64.as_bytes())
                    .map_err(|e| CliError::Usage(format!("--bytes-base64 decode failed: {e}")))?
            } else {
                let s = bytes.ok_or_else(|| {
                    CliError::Usage("tab send requires --bytes or --bytes-base64".into())
                })?;
                if raw {
                    s.into_bytes()
                } else {
                    decode_escapes(&s)
                }
            };
            ui.ack(ops::TAB_WRITE, TabWriteParams { tab_id, data }, json)
                .await?;
        }
        Cmd::Tab(TabCmd::SendFile { tab, paths }) => {
            let tab_id = parse_tab_flag(&tab)?;
            let paths = canonicalize_for_send_file(&paths)?;
            let budget = send_file_budget(paths.len(), timeout_scale());
            let call = ui.client().await?.call(
                ops::TAB_SEND_FILE,
                TabSendFileParams {
                    tab: tab_id.to_string(),
                    paths,
                },
            );
            let result: TabSendFileResult =
                tokio::time::timeout(budget, call).await.map_err(|_| {
                    CliError::Connection(format!(
                        "tab send-file gave up after {}s; the paste may still land in the tab",
                        budget.as_secs()
                    ))
                })??;
            if json {
                print_json(&result)?;
            } else {
                outln!("{}", result.pasted);
            }
        }
        Cmd::Tab(TabCmd::Resize { tab, cols, rows }) => {
            let tab_id = require_tab("tab resize", tab, tab_env)?;
            ui.ack(
                ops::TAB_RESIZE,
                TabResizeParams { tab_id, cols, rows },
                json,
            )
            .await?;
        }
        Cmd::Tab(TabCmd::Dump { tab, scrollback }) => {
            let flag = tab.as_deref().map(parse_tab_flag).transpose()?;
            let result: TabDumpResult = read_tab(ui, ops::TAB_DUMP, flag, tab_env, |tab_id| {
                TabDumpParams { tab_id, scrollback }
            })
            .await?;
            if json {
                print_json(&result)?;
            } else {
                // Plain text: history rows then viewport rows, no
                // separator between them, reconstructing the screen for
                // `roostctl tab dump | grep …` assertions. `scrollback_text`
                // is empty when `--scrollback` is omitted, so this is
                // byte-identical to the pre-flag output.
                for line in &result.scrollback_text {
                    outln!("{line}");
                }
                for line in &result.rows_text {
                    outln!("{line}");
                }
            }
        }
        Cmd::Tab(TabCmd::TakeSize { tab }) => {
            let tab_id = require_tab(
                "tab take-size",
                tab.as_deref().map(parse_tab_flag).transpose()?,
                tab_env,
            )?;
            let result: serde_json::Value = ui
                .call(ops::TAB_TAKE_SIZE, TabTakeSizeParams { tab_id })
                .await?;
            if json {
                print_json(&result)?;
            } else if let Ok(grid) = serde_json::from_value::<TabTakeSizeResult>(result) {
                outln!("{}x{}", grid.cols, grid.rows);
            }
        }
        Cmd::Tab(TabCmd::Memory { tab }) => {
            let flag = tab.as_deref().map(parse_tab_flag).transpose()?;
            let result: TabMemoryUsageResult =
                read_tab(ui, ops::TAB_MEMORY_USAGE, flag, tab_env, |tab_id| {
                    TabMemoryUsageParams { tab_id }
                })
                .await?;
            if json {
                print_json(&result)?;
            } else {
                outln!("{}", memory_line("terminal", &result.terminal));
                if let Some(mirror) = &result.mirror {
                    outln!("{}", memory_line("mirror", mirror));
                }
            }
        }
        Cmd::Tab(TabCmd::Reorder { project_id, order }) => {
            ui.ack(
                ops::TAB_REORDER,
                TabReorderParams {
                    project_id: WireProjectRef::Local(project_id),
                    tab_ids: order.into_iter().map(WireTabRef::Local).collect(),
                },
                json,
            )
            .await?;
        }
        Cmd::Tab(TabCmd::Prompt(args)) => {
            let flag = args.tab.as_deref().map(parse_tab_flag).transpose()?;
            let tab_id = require_tab("tab prompt", flag, tab_env)?;
            let tab_id = events::local_tab("tab prompt", tab_id)?;
            return prompt::run(ui, args, tab_id, json).await;
        }
        Cmd::Tab(TabCmd::Report {
            tab,
            source,
            session_id,
            claim,
            preserve,
            release,
            lifecycle,
            lifecycle_if,
            attention,
            severity,
            title,
            body,
            detail,
            metadata,
        }) => {
            let tab_id = require_tab("tab report", tab, tab_env)?;
            let params = report::build_params(
                tab_id,
                source,
                session_id,
                claim,
                preserve,
                release,
                lifecycle.as_deref(),
                &lifecycle_if,
                &attention,
                &severity,
                title,
                body,
                detail,
                &metadata,
            )?;
            let resp: TabAgentReportResult = ui.call(ops::TAB_AGENT_REPORT, params).await?;
            if json {
                print_json(&resp)?;
            } else if resp.accepted {
                outln!("{}", report::accepted_line(tab_id, &resp.tab));
            } else {
                outln!("{}", report::not_accepted_line(tab_id, &resp.tab));
            }
        }
        Cmd::Screenshot { out, scale } => {
            if json && out.is_none() {
                return Err(CliError::Usage(
                    "--json needs --out: the PNG and the JSON would share stdout".into(),
                ));
            }
            // `scale` range is enforced by clap's value_parser (exit 2).
            let resp: ScreenshotResult =
                ui.call(ops::SCREENSHOT, ScreenshotParams { scale }).await?;
            match out {
                Some(path) => {
                    std::fs::write(&path, &resp.png)
                        .map_err(|e| CliError::Failed(format!("write {}: {e}", path.display())))?;
                    if json {
                        print_json(&serde_json::json!({
                            "out": path.display().to_string(),
                            "bytes": resp.png.len(),
                        }))?;
                    } else {
                        eprintln!(
                            "wrote {} ({}x{} @ {}x, {} bytes)",
                            path.display(),
                            resp.width,
                            resp.height,
                            resp.scale,
                            resp.png.len()
                        );
                    }
                }
                None => stdout::write(&resp.png),
            }
        }
        Cmd::RenderStats { reset } => {
            let stats: AppRenderStatsResult = ui
                .call(ops::APP_RENDER_STATS, AppRenderStatsParams { reset })
                .await?;
            if json {
                print_json(&stats)?;
                return Ok(0);
            }
            let per = |total: i64, calls: i64| {
                if calls > 0 {
                    (total / calls).to_string()
                } else {
                    "-".to_string()
                }
            };
            outln!("refresh_calls    {}", stats.refresh_calls);
            outln!("refresh_nanos    {}", stats.refresh_nanos);
            outln!("rows_rebuilt     {}", stats.rows_rebuilt);
            outln!("cells_walked     {}", stats.cells_walked);
            outln!("draw_calls       {}", stats.draw_calls);
            outln!("draw_nanos       {}", stats.draw_nanos);
            outln!("fill_text_calls  {}", stats.fill_text_calls);
            outln!("view_calls       {}", stats.view_calls);
            outln!("view_nanos       {}", stats.view_nanos);
            outln!("elide_calls      {}", stats.elide_calls);
            outln!("elide_nanos      {}", stats.elide_nanos);
            outln!(
                "ns_per_refresh   {}",
                per(stats.refresh_nanos, stats.refresh_calls)
            );
            outln!(
                "ns_per_draw      {}",
                per(stats.draw_nanos, stats.draw_calls)
            );
            outln!(
                "us_per_view      {}",
                per(stats.view_nanos / 1_000, stats.view_calls)
            );
            outln!(
                "ns_per_elide     {}",
                per(stats.elide_nanos, stats.elide_calls)
            );
        }
        Cmd::Palette(PaletteCmd::Open { kind }) => {
            let state: PaletteStateResult = ui
                .call(ops::PALETTE_OPEN, PaletteOpenParams { kind })
                .await?;
            print_palette(&state, json)?;
        }
        Cmd::Palette(PaletteCmd::State) => {
            let state: PaletteStateResult =
                ui.call(ops::PALETTE_STATE, serde_json::json!({})).await?;
            print_palette(&state, json)?;
        }
        Cmd::Palette(PaletteCmd::Query { query }) => {
            let state: PaletteStateResult = ui
                .call(ops::PALETTE_QUERY, PaletteQueryParams { query })
                .await?;
            print_palette(&state, json)?;
        }
        Cmd::Palette(PaletteCmd::Activate { id }) => {
            let state: PaletteStateResult = ui
                .call(ops::PALETTE_ACTIVATE, PaletteActivateParams { id })
                .await?;
            print_palette(&state, json)?;
        }
        Cmd::Palette(PaletteCmd::Dismiss) => {
            let state: PaletteStateResult =
                ui.call(ops::PALETTE_DISMISS, serde_json::json!({})).await?;
            print_palette(&state, json)?;
        }
        Cmd::Palette(PaletteCmd::Present {
            title,
            placeholder,
            items,
        }) => {
            let raw = match items {
                Some(s) => s,
                None => {
                    let mut buf = String::new();
                    std::io::stdin()
                        .read_to_string(&mut buf)
                        .map_err(|e| CliError::Failed(format!("read items from stdin: {e}")))?;
                    buf
                }
            };
            let parsed = parse_present_items(&raw)?;
            let result: PalettePresentResult = ui
                .call(
                    ops::PALETTE_PRESENT,
                    PalettePresentParams {
                        title,
                        placeholder,
                        items: parsed,
                    },
                )
                .await?;
            if json {
                print_json(&result)?;
            } else if let Some(id) = &result.selected_id {
                outln!("{id}");
            }
            // Dismissed → print nothing; exit 0 either way.
        }
        Cmd::Rpc { op, params } => {
            let value = rpc_params(params)?;
            let result: serde_json::Value = ui.call(&op, value).await?;
            print_json(&result)?;
        }
        Cmd::Host(cmd) => return host::run(&cmd, ui, json).await,
        Cmd::Agent(cmd) => return agent_install::run_over_ipc(&cmd, ui, json).await,
        Cmd::ClaudeHook { .. }
        | Cmd::AgentHook { .. }
        | Cmd::Claude(_)
        | Cmd::Skill { .. }
        | Cmd::Schema
        | Cmd::Doctor { .. }
        | Cmd::Session(_)
        | Cmd::Cli(_) => unreachable!("`run` serves these without the UI socket"),
    }
    Ok(0)
}

const UNKNOWN_SKILL_VERB: &str =
    "unknown `skill` subcommand; `roostctl skill` takes `show`, `install`, `status` and \
     `uninstall`";

fn run_skill(cmd: Option<SkillCmd>, json: bool) -> Result<i32, CliError> {
    match cmd {
        None if json => Err(CliError::Usage(
            "bare `skill` prints help, which has no JSON form; `roostctl skill show --json` \
             prints the skill"
                .into(),
        )),
        None => print_skill_help(),
        Some(SkillCmd::Show { reference }) => {
            let (topic, content) = skill_document(reference.as_deref())?;
            write_skill(&mut std::io::stdout().lock(), json, topic, content)
        }
        Some(SkillCmd::Install(args)) => skill_install::run(&args, json),
        Some(SkillCmd::Status(args)) => skill_install::status::run_status(&args, json),
        Some(SkillCmd::Uninstall(args)) => skill_install::status::run_uninstall(&args, json),
        // External, so the word is never echoed back: an agent that
        // guesses a verb gets one fixed answer.
        Some(SkillCmd::Unknown(words)) => {
            let json = json
                || words
                    .iter()
                    .take_while(|word| *word != "--")
                    .any(|word| word == "--json");
            Ok(report(&CliError::Usage(UNKNOWN_SKILL_VERB.into()), json))
        }
    }
}

fn print_skill_help() -> Result<i32, CliError> {
    use clap::CommandFactory;
    let Err(help) = Args::command().try_get_matches_from(["roostctl", "skill", "--help"]) else {
        return Err(CliError::Failed("clap printed no help for `skill`".into()));
    };
    match help.print() {
        Ok(()) => Ok(0),
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Ok(0),
        Err(e) => Err(CliError::Failed(format!("write the help: {e}"))),
    }
}

/// The file `skill show [reference]` prints, and its `topic`.
fn skill_document(reference: Option<&str>) -> Result<(&'static str, &'static str), CliError> {
    use roost_agent_install::skill_files;
    let Some(name) = reference else {
        return Ok((skill_files::SKILL_NAME, skill_files::skill_md()));
    };
    if let Some((stem, _, text)) = skill_files::references().find(|(stem, _, _)| *stem == name) {
        return Ok((stem, text));
    }
    let names: Vec<&str> = skill_files::references().map(|(stem, _, _)| stem).collect();
    Err(CliError::Usage(if names.is_empty() {
        "no such skill reference: this skill has none; `roostctl skill show` prints SKILL.md".into()
    } else {
        format!(
            "no such skill reference; `roostctl skill show` takes one of: {}",
            names.join(", ")
        )
    }))
}

/// `skill show`'s output. A reader that hung up (`roostctl skill show |
/// head`) got what it wanted, so that is success, as it is for `events`.
fn write_skill(
    out: &mut impl Write,
    json: bool,
    topic: &str,
    content: &str,
) -> Result<i32, CliError> {
    let body = if json {
        let value = serde_json::json!({
            "topic": topic,
            "format": "markdown",
            "content": content,
        });
        serde_json::to_string_pretty(&value)
            .map_err(|e| CliError::Failed(format!("encode the skill as JSON: {e}")))?
            + "\n"
    } else {
        content.to_string()
    };
    match out.write_all(body.as_bytes()).and_then(|()| out.flush()) {
        Ok(()) => Ok(0),
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Ok(0),
        Err(e) => Err(CliError::Failed(format!("write the skill: {e}"))),
    }
}

/// `schema`'s output: the pinned bundle, byte for byte. Unlike
/// [`write_skill`], `--json` never changes this — the file already is
/// the JSON payload — so this takes no `json` flag.
fn write_schema(out: &mut impl Write) -> Result<i32, CliError> {
    match out.write_all(SCHEMA.as_bytes()).and_then(|()| out.flush()) {
        Ok(()) => Ok(0),
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Ok(0),
        Err(e) => Err(CliError::Failed(format!("write the schema: {e}"))),
    }
}

/// `--json`'s output: one pretty-printed document on stdout.
fn print_json<T: Serialize + ?Sized>(value: &T) -> Result<(), CliError> {
    let body = serde_json::to_string_pretty(value)
        .map_err(|e| CliError::Failed(format!("encode the result as JSON: {e}")))?;
    outln!("{body}");
    Ok(())
}

/// Parse the `palette present` items payload. Accepts a bare JSON array
/// of rows or an object with an `items` array (the same shape a Roost
/// provider prints), so a script can pipe either form. Rejects an
/// empty/blank payload so the user gets a clear error instead of an
/// `invalid-param` from the daemon.
fn parse_present_items(raw: &str) -> Result<Vec<PaletteItemView>, CliError> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err(CliError::Usage(
            "no items: pass --items <json> or pipe a JSON array on stdin".into(),
        ));
    }
    let value: serde_json::Value =
        serde_json::from_str(raw).map_err(|e| CliError::Usage(format!("parse items json: {e}")))?;
    let items_value = if value.is_array() {
        value
    } else {
        value.get("items").cloned().ok_or_else(|| {
            CliError::Usage("items json must be an array or have an `items` array".into())
        })?
    };
    let items: Vec<PaletteItemView> = serde_json::from_value(items_value)
        .map_err(|e| CliError::Usage(format!("decode items: {e}")))?;
    if items.is_empty() {
        return Err(CliError::Usage("items list is empty".into()));
    }
    Ok(items)
}

/// `rpc`'s params: the positional argument, `-` for stdin, or `{}` when
/// omitted. Parsed and object-checked before anything is dialled — the
/// same posture [`require_tab`] takes toward a mutating verb's `--tab`.
fn rpc_params(raw: Option<String>) -> Result<serde_json::Value, CliError> {
    let raw = match raw {
        None => return Ok(serde_json::json!({})),
        Some(s) if s == "-" => {
            let mut buf = String::new();
            std::io::stdin()
                .read_to_string(&mut buf)
                .map_err(|e| CliError::Failed(format!("read params from stdin: {e}")))?;
            buf
        }
        Some(s) => s,
    };
    let value: serde_json::Value = serde_json::from_str(&raw)
        .map_err(|e| CliError::Usage(format!("parse params json: {e}")))?;
    if !value.is_object() {
        return Err(CliError::Usage("params must be a JSON object".into()));
    }
    Ok(value)
}

/// Render a [`PaletteStateResult`] for the terminal: a header line, then
/// one row per item with `>` marking the highlighted selection. `--json`
/// emits the structured result verbatim instead.
fn print_palette(state: &PaletteStateResult, json: bool) -> Result<(), CliError> {
    if json {
        return print_json(state);
    }
    if !state.open {
        outln!("palette: closed");
        return Ok(());
    }
    outln!(
        "palette: {} (query {:?}, {} rows)",
        state.frame.as_deref().unwrap_or("?"),
        state.query,
        state.items.len()
    );
    for (i, item) in state.items.iter().enumerate() {
        let marker = if i as u32 == state.selection {
            '>'
        } else {
            ' '
        };
        match &item.subtitle {
            Some(sub) => outln!("{marker} {:<24} {}  — {}", item.id, item.title, sub),
            None => outln!("{marker} {:<24} {}", item.id, item.title),
        }
    }
    Ok(())
}

/// The global flags that pick which UI to talk to. `doctor` needs the
/// selector itself (it reports *how* resolution went), everything else
/// only needs the resolved path — one construction either way.
fn selector(args: &Args) -> TargetSelector {
    TargetSelector {
        socket_override: args.socket.clone(),
        kind_override: args.target.map(BundleProfileKind::from),
    }
}

async fn dial(socket: &Path) -> Result<IpcClient, CliError> {
    IpcClient::connect(socket)
        .await
        .map_err(|e| CliError::Connection(format!("{}: {e}", socket.display())))
}

async fn identify(client: &mut IpcClient) -> Result<IdentifyResult, CliError> {
    Ok(client
        .identify(IdentifyParams {
            client_name: CLIENT_NAME.into(),
            client_version: env!("CARGO_PKG_VERSION").into(),
        })
        .await?)
}

async fn list_tabs(client: &mut IpcClient) -> Result<TabListResult, CliError> {
    Ok(client.call(ops::TAB_LIST, serde_json::json!({})).await?)
}

/// `--cwd`, or `cwd_env` (`$PWD` as `main` resolved it) when the flag is
/// absent. `open` and `project ensure` both need an actual directory —
/// `project.ensure` only reads `cwd` on the create path, but neither verb
/// knows in advance whether this call creates, so both always send one
/// rather than leaving it to the op's own omit-if-you-already-know-it
/// allowance.
fn resolve_cwd(explicit: Option<String>, cwd_env: Option<&str>) -> Result<String, CliError> {
    if let Some(cwd) = explicit {
        return Ok(cwd);
    }
    cwd_env
        .map(str::to_string)
        .ok_or_else(|| CliError::Failed("no --cwd, and $PWD could not be resolved".into()))
}

/// Claude Code hook dispatch. Takes the JSON payload `run` drained from
/// stdin (Claude's contract), maps the event to the reports
/// `roost-agent`'s pure adapter derives, and sends each as a
/// `tab.agent_report`. Best-effort — failures don't surface to Claude,
/// and the caller always exits 0.
async fn run_claude_hook(
    event: &str,
    selector: &TargetSelector,
    target_env: &TargetEnv,
    tab_env: Option<&str>,
    stdin_buf: &[u8],
) {
    let Some(tab_id) = tab_env.and_then(parse_tab_id) else {
        return;
    };
    let Some(payload) = hook_payload(stdin_buf, tab_id) else {
        hook_debug(&format!(
            "claude-hook: unparseable payload for event: {event}"
        ));
        return;
    };

    let reports = canonical_hook_event(event)
        .map(|name| claude_event_to_reports(name, &payload, tab_id))
        .unwrap_or_default();
    if reports.is_empty() {
        hook_debug(&format!("claude-hook: no reports for event: {event}"));
        return;
    }

    // `claude install` writes a `PermissionRequest` entry on this verb,
    // so it carries a decision hook too and is held to the same budget
    // as `agent-hook` — see [`hook::CONNECT_TIMEOUT`].
    //
    // The target resolver, though, is the general one: unlike
    // `agent-hook` this verb is documented as a by-hand debugging tool
    // (`docs/development/claude-testing.md`) that is driven outside a
    // Roost tab, where the default profile path is the only answer
    // there is.
    let Ok(target) = selector.resolve_in(false, target_env).await else {
        return;
    };
    deliver_reports(reports, &target.socket_path).await;
}

/// Read stdin to the shared cap **and keep reading past it**.
///
/// `take(CAP).read_to_end(..)` alone declares EOF at exactly the cap and
/// leaves the rest in the pipe, so a payload one byte over the line
/// hands the writing agent an EPIPE the moment this process exits — the
/// one outcome a hook must never produce. Everything past the cap is
/// discarded (the truncated head no longer parses anyway); what matters
/// is that the writer's `write` returns.
fn drain_stdin() -> Vec<u8> {
    let mut stdin = std::io::stdin().lock();
    let mut buf = Vec::with_capacity(4096);
    let _ = (&mut stdin).take(hook::STDIN_CAP).read_to_end(&mut buf);
    let _ = std::io::copy(&mut stdin, &mut std::io::sink());
    buf
}

/// `{}` on stdout, whatever happened, and never a panic on the way.
///
/// A locked fallible writer rather than `println!`: Rust ignores
/// SIGPIPE, so `println!` turns a reader that has already gone into a
/// panic — exit 101 with no JSON, which is precisely the shape a
/// decision hook may read as a block.
fn hook_answer() {
    let mut stdout = std::io::stdout().lock();
    let _ = stdout.write_all(b"{}\n").and_then(|()| stdout.flush());
}

/// The generic agent hook entrypoint: `roostctl agent-hook <agent>`.
///
/// The event name comes from the payload (`hook_event_name`, or its
/// camelCase twin) rather than from argv, so one installed command
/// string serves every event an agent has. Everything else matches
/// [`run_claude_hook`]: a drained stdin, the `ROOST_TAB_ID` gate, a
/// bounded best-effort dial, and `{}` on stdout whatever happens — the
/// one exception being how the socket is found ([`agent_hook_socket`]).
///
/// Failures are deliberately swallowed rather than returned. The whole
/// contract of this path is exit 0 with `{}` on stdout — a hook that
/// reports its own trouble to a decision dialog may be read as a block —
/// so the only diagnostic channel is `ROOST_DEBUG` on stderr.
async fn run_agent_hook(
    agent: &str,
    selector: &TargetSelector,
    target_env: &TargetEnv,
    tab_env: Option<&str>,
    stdin_buf: &[u8],
) {
    let Some(adapter) = Agent::parse(agent) else {
        hook_debug(&format!("agent-hook: no adapter for agent: {agent}"));
        return;
    };
    let Some(tab_id) = tab_env.and_then(parse_tab_id) else {
        return;
    };
    let Some(socket) = agent_hook_socket(selector, target_env) else {
        hook_debug(&format!("agent-hook {agent}: no ROOST_SOCKET"));
        return;
    };
    let Some(payload) = hook_payload(stdin_buf, tab_id) else {
        hook_debug(&format!("agent-hook {agent}: unparseable payload"));
        return;
    };

    let event = payload_event_name(&payload);
    if event.is_empty() {
        hook_debug(&format!("agent-hook {agent}: payload names no event"));
        return;
    }
    let reports = adapter.event_to_reports(event, &payload, tab_id);
    if reports.is_empty() {
        hook_debug(&format!(
            "agent-hook {agent}: no reports for event: {event}"
        ));
        return;
    }

    deliver_reports(reports, &socket).await;
}

/// The socket `agent-hook` reports into — `ROOST_SOCKET` and nothing
/// else, with `--socket` as the one explicit override.
///
/// Deliberately **not** [`TargetSelector::resolve`]. That ladder falls back to
/// the bundle profile's default path, and this verb runs inside a tab
/// whose `ROOST_TAB_ID` is only meaningful to the Roost that spawned it:
/// with the variable stripped (`env -i`, a sanitized launcher) but the
/// tab id kept, a `SessionStart` would claim tab 7 of some *other*
/// running Roost and evict whatever really owns it. No socket therefore
/// means no report — the drain and `{}` still happen.
///
/// `claude-hook` keeps the general resolver on purpose: it is documented
/// as a by-hand debugging verb driven from outside a tab
/// (`docs/development/claude-testing.md`), where the default path is the
/// only answer there is.
fn agent_hook_socket(selector: &TargetSelector, target_env: &TargetEnv) -> Option<PathBuf> {
    selector.socket_override.clone().or_else(|| {
        target_env
            .socket
            .clone()
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    })
}

/// Dial the UI and send every report — the tail both hook verbs end in,
/// under one budget.
///
/// Separate from its callers so the total budget covers exactly the
/// socket work: the stdin drain above it is a blocking read no timeout
/// could cancel anyway, and draining it is the contract.
///
/// Both verbs are bounded, and by the same numbers: `claude install`
/// writes a `PermissionRequest` entry for `claude-hook` too, so a socket
/// that accepts and never answers would hold a decision dialog open on
/// either path.
async fn deliver_reports(reports: Vec<TabAgentReportParams>, socket: &Path) {
    let scale = timeout_scale();
    let _ = tokio::time::timeout(hook::TOTAL_BUDGET.mul_f64(scale), async move {
        let dialed = tokio::time::timeout(
            hook::CONNECT_TIMEOUT.mul_f64(scale),
            IpcClient::connect(socket),
        )
        .await;
        let Ok(Ok(mut client)) = dialed else {
            return;
        };
        for report in reports {
            let _ = client
                .call::<_, serde_json::Value>(ops::TAB_AGENT_REPORT, report)
                .await;
        }
    })
    .await;
}

/// `ROOST_DEBUG`'s one channel — fallible for the same reason
/// [`hook_answer`] is: `eprintln!` panics when stderr has been closed,
/// and it would do so *before* the `{}` this process owes stdout.
fn hook_debug(message: &str) {
    if std::env::var("ROOST_DEBUG").is_ok() {
        let mut stderr = std::io::stderr().lock();
        let _ = writeln!(stderr, "roostctl {message}");
    }
}

/// `~/.claude/settings.json` (or `$CLAUDE_CONFIG_DIR/settings.json`) —
/// Claude's own global settings file. `agent install claude` / `agent
/// ensure` merge Roost's hook entries into it; `doctor`'s `claude.*`
/// checks read it back. One definition so the two cannot drift about
/// where it lives, and the same resolution
/// `roost_agent_install::home::Home` uses, so `CLAUDE_CONFIG_DIR` means
/// one thing everywhere.
///
/// Before plan 046, `claude install` wrote a Roost-owned file at
/// `~/.config/roost/claude-settings.json` instead — `doctor`'s
/// `agent.claude.legacy_settings` check is what still knows about that
/// retired path.
fn claude_settings_path() -> anyhow::Result<PathBuf> {
    let home = std::env::var("HOME").map_err(|_| anyhow::anyhow!("$HOME not set"))?;
    let dir = std::env::var("CLAUDE_CONFIG_DIR")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .map(|v| {
            let p = PathBuf::from(v);
            if p.is_absolute() {
                p
            } else {
                PathBuf::from(&home).join(p)
            }
        })
        .unwrap_or_else(|| PathBuf::from(&home).join(".claude"));
    Ok(dir.join("settings.json"))
}

/// The legacy path `claude install` used to write, before plan 046.
/// Kept as its own function (rather than inlining the join) so
/// `agent.claude.legacy_settings` and `legacy_claude_uninstall` cannot
/// spell it two ways.
fn legacy_claude_settings_path() -> anyhow::Result<PathBuf> {
    let home = std::env::var("HOME").map_err(|_| anyhow::anyhow!("$HOME not set"))?;
    Ok(PathBuf::from(home)
        .join(".config")
        .join("roost")
        .join("claude-settings.json"))
}

/// `claude install` is now a bare alias of `agent install claude` (plan
/// 046 §3.5). It no longer writes `~/.config/roost/claude-settings.json`
/// or prints a shell alias snippet — wiring happens automatically
/// (`agent-hooks = auto`) via `$ROOST_AGENT_HOOK`, so there is nothing
/// left for a shell alias to route. Exit code follows `agent install`:
/// 0 whether this run wired Claude or found it already wired, matching
/// every other agent verb's "explicit wins" idempotency.
fn claude_install(json: bool) -> Result<i32, CliError> {
    eprintln!(
        "roostctl claude install: alias of `roostctl agent install claude` — it no longer \
         writes ~/.config/roost/claude-settings.json or prints a shell alias. Run `roostctl \
         agent status` to see what is wired, or `roostctl agent uninstall claude` to remove it."
    );
    agent_install::run(
        &agent_install::AgentCmd::Install {
            agent: Some("claude".to_string()),
            all: false,
        },
        json,
    )
}

/// Test-only now: production code stopped writing quoted commands when
/// `claude install` became a bare alias (plan 046 §3.5). Kept for
/// `legacy_claude_settings_matches_generated_shape`'s own tests, which
/// still need to build a fixture shaped like what a pre-046 install
/// wrote — the same shell quoting `roost-cli`'s `doctor::shell_split`
/// has to read back.
/// Held by every test that sets a process-global variable (`$HOME`,
/// `PATH`, …) and by every test that reads a path derived from one: the
/// tests share a process, and a `$HOME` one test points at a temp dir
/// stretches another's session socket past `SUN_LEN` on macOS. A tokio
/// mutex rather than a `std` one: it is the only kind that may be held
/// across an `.await`.
#[cfg(test)]
static TEST_ENV: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[cfg(test)]
fn quote_for_shell(s: &str) -> String {
    let needs_quote = s
        .chars()
        .any(|c| matches!(c, ' ' | '\t' | '"' | '$' | '\\' | '`' | '\''));
    if !needs_quote {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for c in s.chars() {
        if c == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(c);
        }
    }
    out.push('\'');
    out
}

/// Every **complete** event set a shipped `claude install` ever wrote,
/// in canonical spellings. The list is closed: plan 046 retires the
/// writer, so no future release can add a fourth entry, and hard-coding
/// them (rather than pointing at `CLAUDE_HOOK_EVENTS`, which is free to
/// keep growing) is what keeps a real legacy file matching after the
/// adapter learns a new event.
///
/// A file whose event set is not one of these is a file somebody edited
/// — most obviously one trimmed down to the events they cared about —
/// and it is not Roost's to delete.
const LEGACY_GENERATED_EVENT_SETS: [&[&str]; 3] = [
    // `bde60c4` — the first writer. CamelCase keys, kebab-case command
    // tokens; `canonical_hook_event` resolves both.
    &[
        "SessionStart",
        "UserPromptSubmit",
        "Notification",
        "Stop",
        "SessionEnd",
    ],
    // `489b220` added `StopFailure`. This is the set every release up to
    // and including v0.0.19 wrote, so it is the one almost every file in
    // the wild carries.
    &[
        "SessionStart",
        "UserPromptSubmit",
        "Notification",
        "Stop",
        "StopFailure",
        "SessionEnd",
    ],
    // `1f5e9b7` added the five tool events. Never released — only a
    // development build between it and this commit wrote this set.
    &[
        "SessionStart",
        "UserPromptSubmit",
        "PreToolUse",
        "PermissionRequest",
        "PermissionDenied",
        "PostToolUse",
        "PostToolUseFailure",
        "Notification",
        "Stop",
        "StopFailure",
        "SessionEnd",
    ],
];

/// Whether a parsed legacy `claude-settings.json` still holds exactly
/// the shape a previous `claude install` wrote: one top-level key
/// (`hooks`), one of [`LEGACY_GENERATED_EVENT_SETS`] as its complete
/// event set, and under each event exactly one group whose only key is
/// `hooks`, holding exactly one entry whose only keys are `type` and
/// `command` — with that command's trailing token normalizing to its own
/// event through [`canonical_hook_event`].
///
/// Path-agnostic on purpose — the exe path baked into the command varies
/// per machine, which is one of the two reasons plan 046 retires this
/// file — so a match here only claims the *layout* is untouched, not
/// that any particular path is current.
///
/// Everything else about it is deliberately exact, because
/// `agent uninstall claude` **deletes** the file when this returns
/// `true`. A subset of the events, a `timeout` added to an entry, a
/// `matcher` added to a group, a second handler, a foreign top-level
/// key: each of those is somebody's edit, and the promise is that an
/// edited file is left alone and reported rather than removed.
fn legacy_claude_settings_matches_generated_shape(doc: &serde_json::Value) -> bool {
    let Some(obj) = doc.as_object() else {
        return false;
    };
    let [(key, hooks_value)] = obj.iter().collect::<Vec<_>>()[..] else {
        return false;
    };
    if key != "hooks" {
        return false;
    }
    let Some(hooks) = hooks_value.as_object() else {
        return false;
    };

    let mut events: Vec<&'static str> = Vec::with_capacity(hooks.len());
    for (event, groups) in hooks {
        let Some(canonical) = canonical_hook_event(event) else {
            return false;
        };
        // Two spellings of one event is not a shape any writer produced,
        // and it would let a set of the right size pass with an event
        // missing from it.
        if events.contains(&canonical) || !legacy_event_matches(groups, canonical) {
            return false;
        }
        events.push(canonical);
    }
    events.sort_unstable();
    LEGACY_GENERATED_EVENT_SETS.iter().any(|set| {
        let mut set = set.to_vec();
        set.sort_unstable();
        set == events
    })
}

/// One event's value, against what the writer put there: `[{ "hooks":
/// [{ "type": "command", "command": "<exe> claude-hook <event>" }] }]`
/// and nothing besides.
fn legacy_event_matches(groups: &serde_json::Value, event: &'static str) -> bool {
    let Some([group]) = groups.as_array().map(Vec::as_slice) else {
        return false;
    };
    let Some(group) = group.as_object() else {
        return false;
    };
    let [(group_key, entries)] = group.iter().collect::<Vec<_>>()[..] else {
        return false;
    };
    if group_key != "hooks" {
        return false;
    }
    let Some([entry]) = entries.as_array().map(Vec::as_slice) else {
        return false;
    };
    let Some(entry) = entry.as_object() else {
        return false;
    };
    if entry.len() != 2 || entry.get("type").and_then(|t| t.as_str()) != Some("command") {
        return false;
    }
    let Some(command) = entry.get("command").and_then(|c| c.as_str()) else {
        return false;
    };
    let Some(argv) = doctor::shell_split(command) else {
        return false;
    };
    matches!(
        argv.as_slice(),
        [_, sub, token] if sub == "claude-hook" && canonical_hook_event(token) == Some(event)
    )
}

/// `agent uninstall claude` also retires
/// `~/.config/roost/claude-settings.json` — but only when it still holds
/// exactly what `claude install` used to write
/// ([`legacy_claude_settings_matches_generated_shape`]). A file a human
/// has since edited is not Roost's to delete; this leaves it and says
/// so, the same posture the install engine takes toward every other
/// file it does not fully recognize.
///
/// Resolves the path, then defers to [`legacy_claude_uninstall_at`] —
/// which is the whole of the logic, and testable against a temporary
/// directory rather than the developer's own `$HOME`.
fn legacy_claude_uninstall(guard: Guard) {
    let Ok(path) = legacy_claude_settings_path() else {
        return;
    };
    legacy_claude_uninstall_at(&path, guard);
}

/// This is a **delete**, so it takes the same harness jail every other
/// write in the agent-hooks path does. `roost_agent_install` refuses to
/// touch a real dotfile under `ROOST_TEST_MODE=1` without an explicit
/// `ROOST_AGENT_HOOKS_FORCE=1`; a cleanup that ran outside that fence
/// would delete the one file the engine's own guard cannot see.
fn legacy_claude_uninstall_at(path: &Path, guard: Guard) {
    if guard.check().is_err() {
        return;
    }
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
        Err(e) => {
            eprintln!("roostctl agent uninstall: {}: {e}", path.display());
            return;
        }
    };
    let doc: serde_json::Value = match serde_json::from_slice(&bytes) {
        Ok(v) => v,
        Err(_) => {
            eprintln!(
                "roostctl agent uninstall: {} no longer matches the shape `claude install` \
                 wrote; left in place",
                path.display()
            );
            return;
        }
    };
    if !legacy_claude_settings_matches_generated_shape(&doc) {
        eprintln!(
            "roostctl agent uninstall: {} no longer matches the shape `claude install` wrote; \
             left in place — remove it by hand if you no longer need it",
            path.display()
        );
        return;
    }
    match std::fs::remove_file(path) {
        Ok(()) => eprintln!("roostctl agent uninstall: removed {}", path.display()),
        Err(e) => eprintln!("roostctl agent uninstall: {}: {e}", path.display()),
    }
}

/// Decode common Rust-style string escapes from `tab send --bytes`
/// so the user can write `--bytes "ls\n"` from a shell and get the
/// expected newline byte. Unknown escapes pass through verbatim —
/// the goal is convenience, not a full escape grammar. For binary
/// fidelity prefer `--bytes-base64`.
fn decode_escapes(s: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\\' {
            let mut buf = [0u8; 4];
            out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
            continue;
        }
        match chars.next() {
            Some('n') => out.push(b'\n'),
            Some('r') => out.push(b'\r'),
            Some('t') => out.push(b'\t'),
            Some('0') => out.push(0),
            Some('\\') => out.push(b'\\'),
            Some('"') => out.push(b'"'),
            Some('\'') => out.push(b'\''),
            Some('x') => {
                let h = chars.next();
                let l = chars.next();
                if let (Some(h), Some(l)) = (h, l) {
                    if let Ok(b) = u8::from_str_radix(&format!("{h}{l}"), 16) {
                        out.push(b);
                        continue;
                    }
                }
                out.push(b'\\');
                out.push(b'x');
                if let Some(h) = h {
                    let mut buf = [0u8; 4];
                    out.extend_from_slice(h.encode_utf8(&mut buf).as_bytes());
                }
                if let Some(l) = l {
                    let mut buf = [0u8; 4];
                    out.extend_from_slice(l.encode_utf8(&mut buf).as_bytes());
                }
            }
            Some(other) => {
                out.push(b'\\');
                let mut buf = [0u8; 4];
                out.extend_from_slice(other.encode_utf8(&mut buf).as_bytes());
            }
            None => out.push(b'\\'),
        }
    }
    out
}

/// `tab.send_file`'s paths as the op wants them: absolute and existing.
///
/// Canonicalized in **roostctl's** cwd, because that is where the
/// caller typed them and the UI's cwd is not it — the op refuses a
/// relative path for exactly that reason. A path that is not there is
/// this side's error, naming the path, rather than a wire round-trip
/// that comes back saying the same thing later.
fn canonicalize_for_send_file(paths: &[PathBuf]) -> Result<Vec<String>, CliError> {
    paths
        .iter()
        .map(|path| {
            let resolved = std::fs::canonicalize(path)
                .map_err(|e| CliError::Usage(format!("cannot send {}: {e}", path.display())))?;
            resolved.into_os_string().into_string().map_err(|bad| {
                CliError::Usage(format!(
                    "cannot send {}: the resolved path is not valid UTF-8",
                    Path::new(&bad).display()
                ))
            })
        })
        .collect()
}

/// How long `tab send-file` waits for its paste to be queued.
///
/// §3.4 blocks until then "up to the upload budget", and `IpcClient`
/// has no request timeout of its own — so a wedged UI would hang
/// `roostctl` forever. One dial's worth of slack plus §3.3's per-file
/// budget (~298 s for a 10 MiB file at the modelled rate, rounded), and
/// the harness's `ROOST_TEST_TIMEOUT_SCALE` stretches it as it does
/// every other budget.
fn send_file_budget(paths: usize, scale: f64) -> Duration {
    Duration::from_secs(60 + 300 * paths as u64).mul_f64(scale)
}

/// What a verb's `--tab` holds: a bare local id, or a [`WireTabRef`] that
/// can also name a connected host's tab. `ROOST_TAB_ID` is read into the
/// same type, so the env reaches both kinds of verb alike — and a local id
/// in it must be positive, as [`parse_tab_id`] (the hooks' and doctor's
/// reading) requires, or a mutating verb would send `0` rather than refuse.
trait TabRef: Sized {
    fn from_env(raw: &str) -> Option<Self>;
}

impl TabRef for i64 {
    fn from_env(raw: &str) -> Option<Self> {
        parse_tab_id(raw)
    }
}

impl TabRef for WireTabRef {
    fn from_env(raw: &str) -> Option<Self> {
        WireTabRef::parse(raw).filter(|tab| match tab {
            WireTabRef::Local(id) => *id > 0,
            WireTabRef::Host { .. } => true,
        })
    }
}

/// `--tab`, else `ROOST_TAB_ID` (empty counts as unset), else nothing.
fn named_tab<T: TabRef>(flag: Option<T>, tab_env: Option<&str>) -> Result<Option<T>, CliError> {
    match (flag, tab_env.filter(|raw| !raw.is_empty())) {
        (Some(tab), _) => Ok(Some(tab)),
        (None, Some(raw)) => T::from_env(raw)
            .map(Some)
            .ok_or_else(|| CliError::Usage(format!("ROOST_TAB_ID={raw} is not a tab id"))),
        (None, None) => Ok(None),
    }
}

/// The tab a verb in [`MUTATING_TAB_VERBS`] acts on — never the UI's
/// active tab. Pure, so the refusal comes before anything is dialled.
fn require_tab<T: TabRef>(
    verb: &str,
    flag: Option<T>,
    tab_env: Option<&str>,
) -> Result<T, CliError> {
    debug_assert!(
        MUTATING_TAB_VERBS.contains(&verb),
        "{verb} requires a tab but is missing from MUTATING_TAB_VERBS"
    );
    named_tab(flag, tab_env)?.ok_or_else(|| CliError::Usage(NO_TAB.to_string()))
}

/// `tab open --here`'s `$ROOST_TAB_ID`: refused unless the target is this
/// call's inherited `ROOST_SOCKET`, with no `--socket`/`--target` naming
/// another one ([`window::inherited`]) — the only case where
/// `ROOST_TAB_ID` names a tab in this call's own address space (a local
/// session tab included, which [`window::follow`] still redirects to the
/// window that owns it). Otherwise the id space would be wrong, so this
/// is `usage`, exit 2, before anything is dialled.
async fn here_tab(ui: &UiSocket<'_>, tab_env: Option<&str>) -> Result<i64, CliError> {
    // Without ROOST_SOCKET the ladder would auto-detect, which dials.
    let inherited = ui.environment.target.socket.is_some()
        && window::inherited(
            ui.selector,
            ui.selector.diagnose_in(&ui.environment.target).await.origin,
        );
    if !inherited {
        return Err(CliError::Usage(
            "--here needs ROOST_SOCKET with no --socket or --target naming another target: \
             ROOST_TAB_ID would name a tab in the wrong address space"
                .into(),
        ));
    }
    named_tab::<i64>(None, tab_env)?.ok_or_else(|| CliError::Usage(NO_TAB.to_string()))
}

/// A per-tab read (`tab dump`, `tab memory`) of `--tab`, `ROOST_TAB_ID`,
/// or else the UI's active tab.
///
/// A bare id is read off the socket that owns the tabs, the one `wait`
/// reads ([`events::resolve`]): under `local-backend = session` the UI
/// keeps a terminal only for the tab it is showing, so every other tab is
/// the session's to answer, and asking it there is one hop. An
/// `h<host>.<id>` names that client-side terminal itself, so it stays on
/// the UI socket.
async fn read_tab<P: Serialize, R: DeserializeOwned>(
    ui: &mut UiSocket<'_>,
    op: &str,
    flag: Option<WireTabRef>,
    tab_env: Option<&str>,
    params: impl Fn(WireTabRef) -> P,
) -> Result<R, CliError> {
    let named = named_tab(flag, tab_env)?;
    if let Some(tab_id @ WireTabRef::Host { .. }) = named {
        return ui.call(op, params(tab_id)).await;
    }
    let identify = identify(ui.client().await?).await?;
    let tab_id = match named {
        Some(tab) => tab,
        None => WireTabRef::Local(active_tab(&identify)?),
    };
    let source = events::resolve(ui.socket_path(), &identify);
    if source.socket == ui.socket_path() {
        return ui.call(op, params(tab_id)).await;
    }
    Ok(dial(&source.socket).await?.call(op, params(tab_id)).await?)
}

/// `terminal: 802816 bytes resident, 3211264 bytes virtual, 2 pages
/// (primary 2, alternate 0)`.
fn memory_line(label: &str, usage: &MemoryUsage) -> String {
    format!(
        "{label}: {} bytes resident, {} bytes virtual, {} pages (primary {}, alternate {})",
        usage.resident_bytes,
        usage.virtual_bytes,
        usage.primary.pages.saturating_add(usage.alternate.pages),
        usage.primary.pages,
        usage.alternate.pages,
    )
}

/// The UI's active tab, refused when it has none rather than sent
/// `tab_id = 0` for a confusing `not-found`.
fn active_tab(identify: &IdentifyResult) -> Result<i64, CliError> {
    if identify.active_tab_id == 0 {
        return Err(CliError::Usage(
            "no --tab, ROOST_TAB_ID is unset, and the UI reports no active tab; pass --tab".into(),
        ));
    }
    Ok(identify.active_tab_id)
}

/// A `--tab` given as text: a bare id or `h<host>.<id>`, checked before
/// anything is dialled.
fn parse_tab_flag(raw: &str) -> Result<WireTabRef, CliError> {
    WireTabRef::parse(raw).ok_or_else(|| CliError::Usage(format!("invalid --tab reference: {raw}")))
}

/// The `--tab` of a verb that acts on a local tab only. Everything but a
/// host ref goes to clap's own `i64` parser, so what parses (`007`, `+7`)
/// and how the rest is refused are unchanged. A host ref — canonical or
/// not, which is why this is not [`WireTabRef::parse`] — is refused by
/// name, through the command so the refusal keeps clap's Usage block.
#[derive(Clone)]
struct LocalTab;

impl clap::builder::TypedValueParser for LocalTab {
    type Value = i64;

    fn parse_ref(
        &self,
        cmd: &clap::Command,
        arg: Option<&clap::Arg>,
        value: &std::ffi::OsStr,
    ) -> Result<i64, clap::Error> {
        if let Some(host) = value.to_str().filter(|raw| names_a_host(raw)) {
            let bin = cmd.get_bin_name().unwrap_or(cmd.get_name());
            let verb = bin.split_once(' ').map_or(bin, |(_, verb)| verb);
            return Err(cmd.clone().error(
                clap::error::ErrorKind::ValueValidation,
                format!(
                    "{verb} acts on a local tab, so it cannot take the host tab {host}; \
                     pass a bare tab id"
                ),
            ));
        }
        clap::value_parser!(i64).parse_ref(cmd, arg, value)
    }
}

/// `h<digits>.…` in either case: a host ref's shape.
fn names_a_host(raw: &str) -> bool {
    raw.strip_prefix(['h', 'H'])
        .and_then(|rest| rest.split_once('.'))
        .is_some_and(|(host, _)| !host.is_empty() && host.bytes().all(|b| b.is_ascii_digit()))
}

fn parse_state(s: &str) -> Result<TabState, CliError> {
    Ok(match s {
        "none" => TabState::None,
        "running" => TabState::Running,
        "needs_input" => TabState::NeedsInput,
        "idle" => TabState::Idle,
        other => return Err(CliError::Usage(format!("unknown state '{other}'"))),
    })
}

fn format_state(state: TabState) -> &'static str {
    match state {
        TabState::None => "none",
        TabState::Running => "running",
        TabState::NeedsInput => "needs_input",
        TabState::Idle => "idle",
    }
}

/// A span as a `*_ms` JSON number. Saturating: a duration too long for a
/// `u64` of milliseconds is nothing a caller waited out.
fn millis(span: std::time::Duration) -> u64 {
    u64::try_from(span.as_millis()).unwrap_or(u64::MAX)
}

/// The shells `--shell` knows how to hand a command to, as the error
/// that refuses any other one names them.
const SUPPORTED_SHELLS: &str = "sh, bash, zsh, dash, ksh and fish";

/// What `tab open` and `open` run for `-- argv`, after `--hold` and
/// `--shell`, with the caller's `$SHELL`.
fn wrapped_argv(argv: Vec<String>, hold: bool, shell: bool) -> Result<Vec<String>, CliError> {
    let shell_env = std::env::var_os("SHELL");
    let launch = launch_argv(
        argv,
        hold,
        shell,
        shell_env.as_deref(),
        cfg!(target_os = "macos"),
    )?;
    if launch.fell_back {
        let _ = writeln!(
            std::io::stderr().lock(),
            "roostctl: warning: $SHELL is unset or empty; using /bin/sh"
        );
    }
    Ok(launch.argv)
}

#[derive(Debug, PartialEq, Eq)]
struct Launch {
    argv: Vec<String>,
    /// `$SHELL` was unset or empty and the wrapper is `/bin/sh`.
    fell_back: bool,
}

fn launch_argv(
    argv: Vec<String>,
    hold: bool,
    shell: bool,
    shell_env: Option<&std::ffi::OsStr>,
    is_macos: bool,
) -> Result<Launch, CliError> {
    if shell {
        match argv.first() {
            None => {
                return Err(CliError::Usage(
                    "`--shell` needs a command after `--`; a tab with no command already runs \
                     your shell"
                        .into(),
                ))
            }
            Some(program) if program.starts_with('-') => {
                return Err(CliError::Usage(format!(
                    "`--shell` runs a program, and `{program}` would be read as an option"
                )))
            }
            Some(_) => {}
        }
    }
    if argv.is_empty() || !(hold || shell) {
        return Ok(Launch {
            argv,
            fell_back: false,
        });
    }
    let (user_shell, fell_back) = match shell_env {
        None => ("/bin/sh", true),
        Some(value) if value.is_empty() => ("/bin/sh", true),
        Some(value) => match value.to_str() {
            Some(value) => (value, false),
            None => {
                return Err(CliError::Usage(format!(
                    "$SHELL is not valid UTF-8: {}",
                    value.to_string_lossy()
                )))
            }
        },
    };
    let argv = if shell {
        shell_argv(user_shell, &argv, hold, is_macos)?
    } else {
        held_argv(user_shell, &argv)
    };
    Ok(Launch { argv, fell_back })
}

/// `--shell --hold`'s script, run with `$0` the user's shell and the
/// command as `$@`. `set +e` keeps a startup file's `errexit` from ending
/// the shell when the command fails. `trap : INT` keeps a Ctrl-C that ends
/// the command from ending the shell too, which bash and zsh otherwise do,
/// closing the tab; a trapped signal, unlike an ignored one, is back at
/// its default in the command.
const SHELL_HOLD_SCRIPT: &str = r#"set +e; trap : INT; "$@"; trap - INT; exec "$0" -i"#;

/// `argv` run through the user's interactive shell, which reads its
/// startup files first, with the flags a default tab's shell gets (`-l`
/// too on macOS, where a tab is a login shell). The command reaches the
/// shell as positional arguments, never spliced into the script, so it
/// needs no quoting. Without `hold` the command `exec`s over the shell;
/// with it, the shell runs the command and then `exec`s a fresh
/// interactive shell.
///
/// fish has no `$0` slot: everything after its `-c` script is `$argv`,
/// and the `--` keeps fish's own option parser off the command's words.
/// fish abandons its script when a Ctrl-C ends the command, with no
/// `trap` to stop it, so its hold hands the command to `/bin/sh` once
/// fish's startup files have set the environment.
fn shell_argv(
    shell: &str,
    argv: &[String],
    hold: bool,
    is_macos: bool,
) -> Result<Vec<String>, CliError> {
    if !Path::new(shell).is_absolute() {
        return Err(CliError::Usage(format!(
            "`--shell` needs $SHELL to be an absolute path, and it is {shell}"
        )));
    }
    let name = Path::new(shell)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    let posix = match name {
        "sh" | "bash" | "zsh" | "dash" | "ksh" => true,
        "fish" => false,
        _ => {
            return Err(CliError::Usage(format!(
                "`--shell` supports {SUPPORTED_SHELLS}, and $SHELL is {shell}"
            )))
        }
    };
    let mut out = vec![shell.to_string()];
    if is_macos {
        out.push("-l".into());
    }
    out.extend(["-i".into(), "-c".into()]);
    match (posix, hold) {
        (true, false) => out.extend([r#"exec "$@""#.into(), shell.to_string()]),
        (true, true) => out.extend([SHELL_HOLD_SCRIPT.into(), shell.to_string()]),
        (false, false) => out.extend(["exec $argv".into(), "--".into()]),
        (false, true) => out.extend([
            "exec /bin/sh -c $argv[1] $argv[2..-1]".into(),
            "--".into(),
            SHELL_HOLD_SCRIPT.into(),
            shell.to_string(),
        ]),
    }
    out.extend(argv.iter().cloned());
    Ok(out)
}

/// Wrap `argv` (a command) so the tab persists after it exits (hold=true):
/// run the command, then `exec` a fresh interactive shell. Uses the
/// positional-args trick — `"$@"` runs the command, `"$0"` is the shell —
/// so `argv` needs no quoting/escaping. The wrapper is **`/bin/sh`** (so
/// the POSIX `$@`/`$0` work regardless of the user's `$SHELL` — fish, for
/// one, doesn't expose them in `-c`); `$0` is the user's `$SHELL`, which
/// `exec "$0" -i` re-launches interactively. Caller ensures `argv` is
/// non-empty. Mirrors the launcher's hold path (`custom_command::launch_argv`).
fn held_argv(shell: &str, argv: &[String]) -> Vec<String> {
    let mut out = vec![
        "/bin/sh".to_string(),
        "-c".to_string(),
        // `set +e` so an inherited `errexit` can't abort before the
        // `exec` when the command returns nonzero — `--hold` must still
        // hand off to the interactive shell.
        r#"set +e; "$@"; exec "$0" -i"#.to_string(),
        // $0 = the user's shell (re-launched by `exec "$0"`), then $1.. = argv.
        shell.to_string(),
    ];
    out.extend(argv.iter().cloned());
    out
}

/// The project's tab-id order with `new` moved to immediately after
/// `after`. `new` is assumed already present (tab.open appended it). If
/// `after` isn't in the list, the order is returned unchanged (new stays
/// at the end).
fn order_with_after(ids: &[i64], new: i64, after: i64) -> Vec<i64> {
    let base: Vec<i64> = ids.iter().copied().filter(|&id| id != new).collect();
    match base.iter().position(|&id| id == after) {
        Some(i) => {
            let mut out = Vec::with_capacity(ids.len());
            out.extend_from_slice(&base[..=i]);
            out.push(new);
            out.extend_from_slice(&base[i + 1..]);
            out
        }
        None => ids.to_vec(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `--tab` is the one flag that can name a tab on another machine,
    /// so what it accepts is a contract: both spellings parse, and a
    /// non-canonical one is refused rather than normalized — an
    /// aliasing parser would let a crafted `--tab` reach a tab its
    /// literal text never named.
    #[test]
    fn an_explicit_tab_ref_takes_both_spellings_and_only_canonical_ones() {
        assert_eq!(WireTabRef::parse("7"), Some(WireTabRef::Local(7)));
        assert_eq!(
            WireTabRef::parse("h2.7"),
            Some(WireTabRef::Host { host: 2, tab: 7 })
        );
        // `h0.*` is the local id-space, which is always spelled bare.
        for refused in ["h0.7", "007", "+7", "h2.", "", "h.7"] {
            assert!(WireTabRef::parse(refused).is_none(), "{refused:?}");
        }
    }

    /// `--scrollback` defaults to `0` — the wire value that
    /// `TabDumpParams` omits entirely — and otherwise parses through
    /// unvalidated (server-side clamping is the contract, not the CLI).
    #[test]
    fn dump_scrollback_defaults_to_zero_and_otherwise_parses_through() {
        let args = Args::try_parse_from(["roostctl", "tab", "dump", "--tab", "7"])
            .expect("a bare tab id parses");
        let Cmd::Tab(TabCmd::Dump { tab, scrollback }) = args.command else {
            panic!("expected tab dump")
        };
        assert_eq!(tab.as_deref(), Some("7"));
        assert_eq!(scrollback, 0);

        let args = Args::try_parse_from([
            "roostctl",
            "tab",
            "dump",
            "--tab",
            "7",
            "--scrollback",
            "500",
        ])
        .expect("--scrollback takes a count");
        let Cmd::Tab(TabCmd::Dump { scrollback, .. }) = args.command else {
            panic!("expected tab dump")
        };
        assert_eq!(scrollback, 500);
    }

    #[test]
    fn tab_memory_takes_an_optional_tab_of_either_spelling() {
        for (argv, want) in [
            (&["roostctl", "tab", "memory"][..], None),
            (&["roostctl", "tab", "memory", "--tab", "7"][..], Some("7")),
            (
                &["roostctl", "tab", "memory", "--tab", "h2.7"][..],
                Some("h2.7"),
            ),
        ] {
            let args = Args::try_parse_from(argv).expect("tab memory parses");
            let Cmd::Tab(TabCmd::Memory { tab }) = args.command else {
                panic!("expected tab memory")
            };
            assert_eq!(tab.as_deref(), want, "{argv:?}");
        }
    }

    #[test]
    fn a_memory_line_names_the_totals_and_each_screens_pages() {
        use roost_ipc::messages::ScreenMemory;
        let screen = |pages, resident_bytes, virtual_bytes| ScreenMemory {
            pages,
            resident_bytes,
            virtual_bytes,
            ..ScreenMemory::default()
        };
        let usage = MemoryUsage::new(true, screen(2, 800, 3000), screen(1, 200, 1000));
        assert_eq!(
            memory_line("mirror", &usage),
            "mirror: 1000 bytes resident, 4000 bytes virtual, 3 pages (primary 2, alternate 1)"
        );
    }

    /// `tab send-file` requires `--tab` — unlike every other per-tab
    /// verb — and at least one path.
    #[test]
    fn send_file_requires_a_tab_and_at_least_one_path() {
        let args = Args::try_parse_from(["roostctl", "tab", "send-file", "--tab", "h2.7", "a.png"])
            .expect("a tab and a path parse");
        let Cmd::Tab(TabCmd::SendFile { tab, paths }) = args.command else {
            panic!("expected tab send-file")
        };
        assert_eq!(tab, "h2.7");
        assert_eq!(paths, vec![PathBuf::from("a.png")]);

        assert!(
            Args::try_parse_from(["roostctl", "tab", "send-file", "a.png"]).is_err(),
            "--tab must not fall back to the active tab"
        );
        assert!(
            Args::try_parse_from(["roostctl", "tab", "send-file", "--tab", "h2.7"]).is_err(),
            "a send with no files is a typo, not an empty batch"
        );
    }

    /// Paths are resolved in **roostctl's** cwd before they go on the
    /// wire, and a path that is not there is this side's error, naming
    /// the path.
    #[test]
    fn send_file_canonicalizes_in_its_own_cwd_and_names_a_missing_path() {
        let exe = std::env::current_exe().expect("the test binary is a real file");
        let canonical = std::fs::canonicalize(&exe).expect("canonicalize");
        let dir = canonical.parent().expect("the binary has a directory");

        // A detour through `..` is the same file once resolved: what
        // goes on the wire is absolute, `..`-free and symlink-free.
        let indirect = dir
            .join("..")
            .join(dir.file_name().expect("a named directory"))
            .join(canonical.file_name().expect("a named file"));
        assert_eq!(
            canonicalize_for_send_file(&[indirect]).expect("an existing path resolves"),
            vec![canonical.to_string_lossy().to_string()]
        );

        for missing in [
            PathBuf::from("roost-047-no-such-file"),
            std::env::temp_dir().join("roost-047-no-such-file"),
        ] {
            let error = canonicalize_for_send_file(std::slice::from_ref(&missing))
                .expect_err("a path that is not there is our error, not the wire's");
            assert!(
                error.message().contains(&missing.display().to_string()),
                "{error:?}"
            );
            assert_eq!(error.code(), "usage");
        }
    }

    /// A5 / §3.4: the block is bounded, and the bound grows with the
    /// batch rather than being one flat number a big drop outruns.
    #[test]
    fn the_send_file_wait_is_one_dial_plus_a_per_file_upload_budget() {
        assert_eq!(send_file_budget(1, 1.0), Duration::from_secs(360));
        assert_eq!(send_file_budget(4, 1.0), Duration::from_secs(1260));
        assert_eq!(
            send_file_budget(4, 2.5),
            Duration::from_secs(3150),
            "a scaled harness stretches it like every other budget"
        );
        assert!(
            send_file_budget(1, 1.0) > roost_ipc::session_launch::IPC_TIMEOUT,
            "and it is never the ordinary request timeout"
        );
    }

    #[test]
    fn held_argv_wraps_command_and_execs_shell() {
        let argv = held_argv("/bin/zsh", &["shed".into(), "console".into(), "x".into()]);
        assert_eq!(
            argv,
            vec![
                "/bin/sh", // POSIX wrapper (works even if $SHELL is fish)
                "-c",
                r#"set +e; "$@"; exec "$0" -i"#,
                "/bin/zsh", // $0 — the user's shell, re-launched interactively
                "shed",     // $1
                "console",  // $2
                "x",        // $3
            ]
        );
    }

    fn words(argv: &[&str]) -> Vec<String> {
        argv.iter().map(|word| (*word).to_string()).collect()
    }

    fn os(value: &str) -> Option<&std::ffi::OsStr> {
        Some(std::ffi::OsStr::new(value))
    }

    fn shell_launch(shell: &str, hold: bool, is_macos: bool) -> Vec<String> {
        launch_argv(
            words(&["claude", "--name", "a b"]),
            hold,
            true,
            os(shell),
            is_macos,
        )
        .expect("a supported shell")
        .argv
    }

    #[test]
    fn shell_hands_a_posix_shell_the_command_as_positional_arguments() {
        for shell in [
            "/bin/sh",
            "/bin/bash",
            "/usr/bin/zsh",
            "/bin/dash",
            "/bin/ksh",
        ] {
            assert_eq!(
                shell_launch(shell, false, false),
                words(&[
                    shell,
                    "-i",
                    "-c",
                    r#"exec "$@""#,
                    shell,
                    "claude",
                    "--name",
                    "a b"
                ]),
                "{shell}, Linux"
            );
            assert_eq!(
                shell_launch(shell, false, true),
                words(&[
                    shell,
                    "-l",
                    "-i",
                    "-c",
                    r#"exec "$@""#,
                    shell,
                    "claude",
                    "--name",
                    "a b"
                ]),
                "{shell}, macOS"
            );
        }
    }

    #[test]
    fn shell_with_hold_runs_the_command_then_execs_a_fresh_shell() {
        let shell = "/bin/bash";
        let script = r#"set +e; trap : INT; "$@"; trap - INT; exec "$0" -i"#;
        assert_eq!(
            shell_launch(shell, true, false),
            words(&[shell, "-i", "-c", script, shell, "claude", "--name", "a b"])
        );
        assert_eq!(
            shell_launch(shell, true, true),
            words(&[shell, "-l", "-i", "-c", script, shell, "claude", "--name", "a b"])
        );
    }

    /// The command's words follow `--` as fish's `$argv`; with `--hold`,
    /// `$argv[1]` is `/bin/sh`'s hold script and `$argv[2..-1]` its `$0`
    /// and the command.
    #[test]
    fn shell_hands_fish_the_command_as_argv() {
        let fish = "/usr/local/bin/fish";
        let script = r#"set +e; trap : INT; "$@"; trap - INT; exec "$0" -i"#;
        let hold = "exec /bin/sh -c $argv[1] $argv[2..-1]";
        assert_eq!(
            shell_launch(fish, false, false),
            words(&[
                fish,
                "-i",
                "-c",
                "exec $argv",
                "--",
                "claude",
                "--name",
                "a b"
            ])
        );
        assert_eq!(
            shell_launch(fish, false, true),
            words(&[
                fish,
                "-l",
                "-i",
                "-c",
                "exec $argv",
                "--",
                "claude",
                "--name",
                "a b"
            ])
        );
        assert_eq!(
            shell_launch(fish, true, false),
            words(&[fish, "-i", "-c", hold, "--", script, fish, "claude", "--name", "a b"])
        );
        assert_eq!(
            shell_launch(fish, true, true),
            words(&[fish, "-l", "-i", "-c", hold, "--", script, fish, "claude", "--name", "a b"])
        );
    }

    #[test]
    fn shell_refuses_a_shell_it_cannot_hand_a_command_to() {
        for shell in [
            "/bin/csh",
            "/bin/tcsh",
            "/usr/bin/nu",
            "/usr/bin/xonsh",
            "/opt/bash5",
        ] {
            let error = launch_argv(words(&["x"]), false, true, os(shell), false)
                .expect_err("an unsupported shell");
            assert_eq!(error.exit_code(), 2, "{error:?}");
            assert_eq!(
                error.message(),
                format!(
                    "`--shell` supports sh, bash, zsh, dash, ksh and fish, and $SHELL is {shell}"
                )
            );
        }
    }

    #[test]
    fn shell_refuses_a_relative_shell_path() {
        for shell in ["bash", "bin/zsh", "./fish"] {
            let error = launch_argv(words(&["x"]), true, true, os(shell), false)
                .expect_err("a relative $SHELL");
            assert_eq!(error.code(), "usage", "{error:?}");
            assert!(error.message().contains("absolute path"), "{error:?}");
        }
    }

    #[test]
    fn a_shell_that_is_not_utf8_is_a_usage_error_not_an_unset_one() {
        use std::os::unix::ffi::OsStrExt;
        let shell = std::ffi::OsStr::from_bytes(b"/bin/\xffsh");
        for (hold, through_shell) in [(false, true), (true, false), (true, true)] {
            let error = launch_argv(words(&["x"]), hold, through_shell, Some(shell), false)
                .expect_err("a non-UTF-8 $SHELL");
            assert_eq!(error.code(), "usage", "{error:?}");
            assert!(error.message().contains("not valid UTF-8"), "{error:?}");
        }
    }

    #[test]
    fn shell_refuses_a_program_that_reads_as_an_option() {
        for shell in [
            "/bin/bash",
            "/bin/zsh",
            "/bin/ksh",
            "/bin/dash",
            "/usr/bin/fish",
        ] {
            for hold in [false, true] {
                let error = launch_argv(words(&["-c", "foo"]), hold, true, os(shell), false)
                    .expect_err("a leading -");
                assert_eq!(error.code(), "usage", "{shell}: {error:?}");
                assert!(error.message().contains("`-c`"), "{error:?}");
            }
        }
    }

    #[test]
    fn shell_without_a_command_is_a_usage_error() {
        let error =
            launch_argv(Vec::new(), true, true, os("/bin/bash"), false).expect_err("no command");
        assert_eq!(error.code(), "usage");
        assert!(
            error.message().contains("needs a command after `--`"),
            "{error:?}"
        );
    }

    #[test]
    fn an_unset_or_empty_shell_falls_back_to_bin_sh_and_says_so() {
        for shell_env in [None, os("")] {
            let shell = launch_argv(words(&["make"]), false, true, shell_env, false).unwrap();
            assert!(shell.fell_back);
            assert_eq!(
                shell.argv,
                words(&["/bin/sh", "-i", "-c", r#"exec "$@""#, "/bin/sh", "make"])
            );
            let hold = launch_argv(words(&["make"]), true, false, shell_env, false).unwrap();
            assert!(hold.fell_back);
            assert_eq!(hold.argv, held_argv("/bin/sh", &words(&["make"])));
        }
    }

    #[test]
    fn a_command_given_as_is_reads_no_shell() {
        for (argv, hold) in [
            (words(&["htop"]), false),
            (Vec::new(), true),
            (Vec::new(), false),
        ] {
            assert_eq!(
                launch_argv(argv.clone(), hold, false, None, false),
                Ok(Launch {
                    argv,
                    fell_back: false
                })
            );
        }
        assert_eq!(
            launch_argv(words(&["make"]), true, false, os("/bin/zsh"), true)
                .unwrap()
                .argv,
            held_argv("/bin/zsh", &words(&["make"]))
        );
    }

    /// `--shell`'s argv run by real shells: a throwaway `HOME` whose
    /// startup file (`.bashrc`, `.zshrc`, dash's `$ENV`, fish's
    /// `config.fish`) is the only thing that puts `bin` on `PATH`, and a
    /// probe in `bin` that records its arguments, NUL-terminated, then
    /// exits 7. Every startup-file run and probe run appends a line to
    /// `log`, so the order shows. A shell that is not installed is skipped;
    /// fish is the one on `PATH`, or `$ROOST_TEST_FISH`. Linux's flags
    /// everywhere: macOS's `-l` reads login files instead, and the argv
    /// tests above pin it.
    ///
    /// Each shell starts in a session of its own through `setsid(1)` where
    /// there is one: an interactive shell takes over its controlling
    /// terminal, which would stop a suite run from a terminal with
    /// SIGTTIN. Without `setsid(1)` (macOS) a shell is spawned directly,
    /// so the cases run only when this process has no controlling
    /// terminal (CI), and are skipped from a terminal.
    mod through_a_real_shell {
        use super::*;
        use std::process::{Command, ExitStatus, Stdio};
        use std::time::Instant;

        const ARGS: [&str; 9] = [
            "two words",
            "it's",
            r#"say "hi""#,
            "$HOME",
            r"back\slash",
            "line\nbreak",
            "*",
            "",
            "--version",
        ];

        const SETSID: &str = "/usr/bin/setsid";

        struct World {
            _scratch: tempfile::TempDir,
            home: PathBuf,
            log: PathBuf,
            args: PathBuf,
        }

        impl World {
            /// `errexit`: the POSIX startup files also `set -e`.
            fn new(errexit: bool) -> Self {
                let scratch = tempfile::tempdir().expect("scratch");
                let root = scratch.path().to_path_buf();
                let home = root.join("home");
                let bin = root.join("bin");
                let log = root.join("log");
                let args = root.join("args");
                let fish_config = home.join(".config").join("fish");
                std::fs::create_dir_all(&fish_config).expect("home");
                std::fs::create_dir_all(&bin).expect("bin");
                let rc = format!(
                    "{}PATH='{}':\"$PATH\"; export PATH\necho rc >> '{}'\n",
                    if errexit { "set -e\n" } else { "" },
                    bin.display(),
                    log.display()
                );
                for name in [".bashrc", ".zshrc", ".shrc"] {
                    std::fs::write(home.join(name), &rc).expect("startup file");
                }
                std::fs::write(
                    fish_config.join("config.fish"),
                    format!(
                        "set -gx PATH '{}' $PATH\necho rc >> '{}'\n",
                        bin.display(),
                        log.display()
                    ),
                )
                .expect("config.fish");
                let probe = bin.join("roost-shell-probe");
                std::fs::write(
                    &probe,
                    format!(
                        "#!/bin/sh\necho probe >> '{}'\nprintf '%s\\0' \"$@\" > '{}'\nexit 7\n",
                        log.display(),
                        args.display()
                    ),
                )
                .expect("probe");
                let mut mode = std::fs::metadata(&probe).expect("probe").permissions();
                std::os::unix::fs::PermissionsExt::set_mode(&mut mode, 0o755);
                std::fs::set_permissions(&probe, mode).expect("chmod");
                World {
                    _scratch: scratch,
                    home,
                    log,
                    args,
                }
            }

            fn run(&self, argv: &[String]) -> ExitStatus {
                let mut command = if Path::new(SETSID).is_file() {
                    let mut command = Command::new(SETSID);
                    command.arg("--wait").args(argv);
                    command
                } else {
                    let mut command = Command::new(&argv[0]);
                    command.args(&argv[1..]);
                    command
                };
                let mut child = command
                    .env_clear()
                    .env("PATH", "/usr/bin:/bin")
                    .env("HOME", &self.home)
                    .env("ENV", self.home.join(".shrc"))
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .expect("spawn the shell");
                let deadline = Instant::now() + Duration::from_secs(30);
                loop {
                    if let Some(status) = child.try_wait().expect("poll the shell") {
                        return status;
                    }
                    if Instant::now() > deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        panic!("{argv:?} still running after 30 s");
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
            }

            fn log(&self) -> String {
                std::fs::read_to_string(&self.log).unwrap_or_default()
            }

            fn args(&self) -> Vec<String> {
                let bytes = std::fs::read(&self.args).expect("the probe ran");
                let text = String::from_utf8(bytes).expect("UTF-8 arguments");
                let mut records: Vec<String> = text.split('\0').map(str::to_string).collect();
                assert_eq!(
                    records.pop().as_deref(),
                    Some(""),
                    "NUL-terminated: {text:?}"
                );
                records
            }
        }

        fn installed(name: &str) -> Option<String> {
            if name == "fish" {
                if let Some(fish) = std::env::var_os("ROOST_TEST_FISH") {
                    return Some(fish.to_string_lossy().into_owned());
                }
            }
            let path = std::env::var_os("PATH").unwrap_or_default();
            ["/bin", "/usr/bin"]
                .iter()
                .map(PathBuf::from)
                .chain(std::env::split_paths(&path))
                .map(|dir| dir.join(name))
                .find(|path| path.is_absolute() && path.is_file())
                .map(|path| path.display().to_string())
        }

        fn probe_argv(shell: &str, hold: bool) -> Vec<String> {
            let mut argv = words(&["roost-shell-probe"]);
            argv.extend(words(&ARGS));
            launch_argv(argv, hold, true, os(shell), false)
                .expect("a supported shell")
                .argv
        }

        fn runs_the_command_found_through_the_startup_file(name: &str) {
            let Some(shell) = installed(name) else {
                eprintln!("skipped: no {name} installed");
                return;
            };
            let world = World::new(false);
            let status = world.run(&probe_argv(&shell, false));
            assert_eq!(
                world.log(),
                "rc\nprobe\n",
                "{name}: rc once, then the command"
            );
            assert_eq!(world.args(), words(&ARGS), "{name}");
            assert_eq!(
                status.code(),
                Some(7),
                "{name}: the command's own exit status"
            );
        }

        fn with_hold_runs_the_command_then_a_fresh_interactive_shell(name: &str, errexit: bool) {
            let Some(shell) = installed(name) else {
                eprintln!("skipped: no {name} installed");
                return;
            };
            let world = World::new(errexit);
            world.run(&probe_argv(&shell, true));
            assert_eq!(
                world.log(),
                "rc\nprobe\nrc\n",
                "{name} (errexit {errexit}): the command ran despite exiting 7, then a new \
                 interactive shell read its startup file (and stdin's EOF ended it)"
            );
            assert_eq!(world.args(), words(&ARGS), "{name}");
        }

        /// Why a real shell cannot run here without taking this process's
        /// terminal: no `setsid(1)`, and a controlling terminal to take.
        fn would_take_the_terminal() -> Option<&'static str> {
            let terminal = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open("/dev/tty");
            (!Path::new(SETSID).is_file() && terminal.is_ok())
                .then_some("no setsid(1) to keep an interactive shell off this terminal")
        }

        fn every_case(name: &str) {
            if let Some(why) = would_take_the_terminal() {
                eprintln!("skipped: {why}");
                return;
            }
            runs_the_command_found_through_the_startup_file(name);
            with_hold_runs_the_command_then_a_fresh_interactive_shell(name, false);
            if name != "fish" {
                with_hold_runs_the_command_then_a_fresh_interactive_shell(name, true);
            }
        }

        #[test]
        fn bash() {
            every_case("bash");
        }

        #[test]
        fn zsh() {
            every_case("zsh");
        }

        #[test]
        fn dash() {
            every_case("dash");
        }

        #[test]
        fn fish() {
            every_case("fish");
        }
    }

    #[test]
    fn order_with_after_places_new_after_target() {
        // tab.open appended `3`; move it after `1`.
        assert_eq!(order_with_after(&[1, 2, 3], 3, 1), vec![1, 3, 2]);
        // After the (now second-to-last) tab — a no-op shuffle.
        assert_eq!(order_with_after(&[1, 2, 3], 3, 2), vec![1, 2, 3]);
        // `after` not present → unchanged (new stays at the end).
        assert_eq!(order_with_after(&[1, 2, 3], 3, 99), vec![1, 2, 3]);
    }

    #[test]
    fn decode_escapes_handles_common_sequences() {
        assert_eq!(decode_escapes(r"ls\n"), b"ls\n");
        assert_eq!(decode_escapes(r"\r\t\0"), b"\r\t\0");
        assert_eq!(decode_escapes(r"\\path"), b"\\path");
        assert_eq!(decode_escapes(r"\x1b[31m"), b"\x1b[31m");
    }

    #[test]
    fn decode_escapes_passes_unknown_through_verbatim() {
        // `\q` is not a recognized escape — both the backslash and
        // the char survive.
        assert_eq!(decode_escapes(r"\q"), b"\\q");
        // Trailing backslash with no follower.
        assert_eq!(decode_escapes(r"trail\"), b"trail\\");
        // Malformed `\x` (only one hex digit) — emit the literal.
        assert_eq!(decode_escapes(r"\xZ"), b"\\xZ");
    }

    #[test]
    fn decode_escapes_preserves_utf8() {
        // Non-escaped multi-byte characters pass through byte-for-byte.
        assert_eq!(decode_escapes("café"), "café".as_bytes());
    }

    #[test]
    fn quote_for_shell_passes_safe_strings() {
        assert_eq!(quote_for_shell("simple"), "simple");
        assert_eq!(
            quote_for_shell("/usr/local/bin/roostctl"),
            "/usr/local/bin/roostctl"
        );
    }

    #[test]
    fn quote_for_shell_wraps_special_chars() {
        assert_eq!(quote_for_shell("has space"), "'has space'");
        assert_eq!(quote_for_shell("a$b"), "'a$b'");
        assert_eq!(quote_for_shell("it's"), "'it'\\''s'");
    }

    #[test]
    fn target_arg_maps_to_profile_kind() {
        assert!(matches!(
            BundleProfileKind::from(TargetArg::Mac),
            BundleProfileKind::Mac
        ));
        assert!(matches!(
            BundleProfileKind::from(TargetArg::Linux),
            BundleProfileKind::Linux
        ));
        assert!(matches!(
            BundleProfileKind::from(TargetArg::Iced),
            BundleProfileKind::Iced
        ));
        assert!(matches!(
            BundleProfileKind::from(TargetArg::Session),
            BundleProfileKind::Session
        ));
    }

    /// `--target session` (#475): explicit-only targeting of the
    /// headless `roost-session` daemon. Unlike the other three values,
    /// `session` has no `ROOST_BUNDLE_PROFILE` equivalent (pinned by
    /// `roost_ipc::target`'s HS-0 fence,
    /// `session_is_not_a_roostctl_target`, which stays unchanged) and is
    /// never an auto-detect candidate — naming it here is the only way
    /// in besides `--socket`.
    #[test]
    fn session_is_an_explicit_target_flag_value() {
        use clap::ValueEnum;
        assert!(TargetArg::from_str("session", true).is_ok());
        assert_eq!(
            TargetArg::value_variants()
                .iter()
                .filter_map(|v| v.to_possible_value().map(|p| p.get_name().to_string()))
                .collect::<Vec<_>>(),
            vec!["mac", "linux", "iced", "session"]
        );
    }

    /// `roostctl --target session tab list` parses: clap accepts
    /// `session` ahead of any subcommand, same as `mac`/`linux`/`iced`.
    #[test]
    fn target_session_flag_parses_ahead_of_a_subcommand() {
        let args = Args::try_parse_from(["roostctl", "--target", "session", "tab", "list"])
            .expect("--target session parses");
        assert!(matches!(args.target, Some(TargetArg::Session)));
    }

    /// The two hook verbs, as the installed configs spell them.
    /// `agent-hook` takes the *agent*, never an event — the event comes
    /// from the payload, which is what lets one command string serve
    /// every event an agent has.
    #[test]
    fn both_hook_verbs_parse_from_argv() {
        let args = Args::try_parse_from(["roostctl", "agent-hook", "claude"]).unwrap();
        assert!(matches!(args.command, Cmd::AgentHook { agent } if agent == "claude"));
        // An agent with no adapter still parses: refusing here would
        // make a stale config exit non-zero at a decision dialog.
        assert!(Args::try_parse_from(["roostctl", "agent-hook", "amp"]).is_ok());
        assert!(Args::try_parse_from(["roostctl", "agent-hook"]).is_err());

        let legacy = Args::try_parse_from(["roostctl", "claude-hook", "Stop"]).unwrap();
        assert!(matches!(legacy.command, Cmd::ClaudeHook { event } if event == "Stop"));
    }

    /// The exact document a shipped writer produced — the complete
    /// event set, one group and one entry per event, every command
    /// `<exe> claude-hook <its own key>` — matches, whatever the exe
    /// path is (the path is the thing that varies per machine), and for
    /// every set that ever shipped.
    #[test]
    fn every_generated_event_set_matches() {
        for events in LEGACY_GENERATED_EVENT_SETS {
            for exe in ["/usr/local/bin/roostctl", "/Apps/My Roost.app/roostctl"] {
                let doc = legacy_document(exe, events, |event| event.to_string());
                assert!(
                    legacy_claude_settings_matches_generated_shape(&doc),
                    "{exe}: {doc}"
                );
            }
        }
    }

    /// The kebab-case command tokens the first writer (`bde60c4`) used
    /// under CamelCase keys normalize through `canonical_hook_event` the
    /// same as the canonical ones, so the oldest file in the wild still
    /// matches.
    #[test]
    fn the_first_writers_kebab_case_commands_still_match() {
        let doc = legacy_document(
            "/usr/local/bin/roostctl",
            LEGACY_GENERATED_EVENT_SETS[0],
            |event| match event {
                "SessionStart" => "session-start".into(),
                "UserPromptSubmit" => "prompt-submit".into(),
                "Notification" => "notification".into(),
                "Stop" => "stop".into(),
                "SessionEnd" => "session-end".into(),
                other => other.to_string(),
            },
        );
        assert!(
            legacy_claude_settings_matches_generated_shape(&doc),
            "{doc}"
        );
    }

    /// A generated document over `events`, with each event's command
    /// token spelled by `token`.
    fn legacy_document(
        exe: &str,
        events: &[&str],
        token: impl Fn(&str) -> String,
    ) -> serde_json::Value {
        let exe_quoted = quote_for_shell(exe);
        let hooks: serde_json::Map<String, serde_json::Value> = events
            .iter()
            .map(|event| {
                (
                    (*event).to_string(),
                    serde_json::json!([{
                        "hooks": [{
                            "type": "command",
                            "command": format!("{exe_quoted} claude-hook {}", token(event)),
                        }]
                    }]),
                )
            })
            .collect();
        serde_json::json!({ "hooks": hooks })
    }

    /// The whole point of the tightening: a file trimmed to the events
    /// its owner cared about is a **hand-edited** file, and
    /// `agent uninstall claude` may not delete it. A subset of a
    /// generated set — including the single-event case a looser matcher
    /// accepted — is the commonest edit there is.
    #[test]
    fn an_event_set_no_writer_produced_does_not_match() {
        let full = LEGACY_GENERATED_EVENT_SETS[1];
        let cases: &[&[&str]] = &[
            // Trimmed to one event, and to a few.
            &["Stop"],
            &["Stop", "SessionEnd"],
            &full[..full.len() - 1],
            // A complete set plus an event that set never carried.
            &[
                "SessionStart",
                "UserPromptSubmit",
                "Notification",
                "Stop",
                "StopFailure",
                "SessionEnd",
                "PreToolUse",
            ],
        ];
        for events in cases {
            let doc = legacy_document("/usr/local/bin/roostctl", events, |e| e.to_string());
            assert!(
                !legacy_claude_settings_matches_generated_shape(&doc),
                "{events:?} should not match: {doc}"
            );
        }
    }

    /// Two spellings of one event fill a set to the right size while an
    /// event is actually missing from it.
    #[test]
    fn one_event_under_two_spellings_does_not_match() {
        let mut doc = legacy_document(
            "/usr/local/bin/roostctl",
            LEGACY_GENERATED_EVENT_SETS[1],
            |e| e.to_string(),
        );
        let hooks = doc["hooks"].as_object_mut().unwrap();
        hooks.remove("SessionEnd");
        hooks.insert(
            "session-end".into(),
            serde_json::json!([{"hooks": [{
                "type": "command",
                "command": "/usr/local/bin/roostctl claude-hook session-end",
            }]}]),
        );
        // That one is still a real generated file, spelled the old way.
        assert!(
            legacy_claude_settings_matches_generated_shape(&doc),
            "{doc}"
        );

        // But both spellings at once is not.
        doc["hooks"].as_object_mut().unwrap().insert(
            "SessionEnd".into(),
            serde_json::json!([{"hooks": [{
                "type": "command",
                "command": "/usr/local/bin/roostctl claude-hook SessionEnd",
            }]}]),
        );
        assert!(
            !legacy_claude_settings_matches_generated_shape(&doc),
            "{doc}"
        );
    }

    /// A field added anywhere inside the generated shape is an edit: a
    /// `timeout` or a `matcher` are the two Claude's own docs invite,
    /// and the writer emitted neither.
    #[test]
    fn a_field_the_writer_never_emitted_does_not_match() {
        let inject: &[(&str, &str, serde_json::Value)] = &[
            ("entry", "timeout", serde_json::json!(30)),
            ("entry", "note", serde_json::json!("mine")),
            ("group", "matcher", serde_json::json!("*")),
            ("group", "note", serde_json::json!("mine")),
        ];
        for (where_, key, value) in inject {
            let mut doc = legacy_document(
                "/usr/local/bin/roostctl",
                LEGACY_GENERATED_EVENT_SETS[1],
                |e| e.to_string(),
            );
            assert!(legacy_claude_settings_matches_generated_shape(&doc));
            let group = &mut doc["hooks"]["Stop"][0];
            let target = match *where_ {
                "entry" => &mut group["hooks"][0],
                _ => group,
            };
            target
                .as_object_mut()
                .unwrap()
                .insert((*key).to_string(), value.clone());
            assert!(
                !legacy_claude_settings_matches_generated_shape(&doc),
                "{where_}.{key} should not match: {doc}"
            );
        }
    }

    /// Every other way a human (or a foreign tool) touching the file
    /// stops it from matching: an extra top-level key, a second group, a
    /// second handler, a non-command type, a command pointing at the
    /// wrong event or at another subcommand entirely, and a key
    /// `roost-agent` cannot resolve at all.
    #[test]
    fn a_hand_edited_or_foreign_document_does_not_match() {
        let full = |mutate: &dyn Fn(&mut serde_json::Value)| {
            let mut doc = legacy_document(
                "/usr/local/bin/roostctl",
                LEGACY_GENERATED_EVENT_SETS[1],
                |e| e.to_string(),
            );
            mutate(&mut doc);
            doc
        };
        let cases: Vec<serde_json::Value> = vec![
            serde_json::json!({}),
            serde_json::json!({"hooks": {}}),
            full(&|doc| {
                doc.as_object_mut()
                    .unwrap()
                    .insert("permissions".into(), serde_json::json!({}));
            }),
            full(&|doc| {
                doc["hooks"]["Stop"].as_array_mut().unwrap().push(
                    serde_json::json!({"hooks": [{"type": "command", "command": "echo mine"}]}),
                );
            }),
            full(&|doc| {
                doc["hooks"]["Stop"][0]["hooks"]
                    .as_array_mut()
                    .unwrap()
                    .push(serde_json::json!({"type": "command", "command": "echo mine"}));
            }),
            full(&|doc| {
                doc["hooks"]["Stop"][0]["hooks"][0]["type"] = serde_json::json!("prompt");
            }),
            full(&|doc| {
                doc["hooks"]["Stop"][0]["hooks"][0]["command"] =
                    serde_json::json!("/usr/local/bin/roostctl claude-hook SessionEnd");
            }),
            full(&|doc| {
                doc["hooks"]["Stop"][0]["hooks"][0]["command"] =
                    serde_json::json!("/usr/local/bin/roostctl tab list");
            }),
            full(&|doc| {
                let hooks = doc["hooks"].as_object_mut().unwrap();
                let stop = hooks.remove("Stop").unwrap();
                hooks.insert("NotAnEvent".into(), stop);
            }),
        ];
        for (i, doc) in cases.iter().enumerate() {
            assert!(
                !legacy_claude_settings_matches_generated_shape(doc),
                "case {i} should not match: {doc}"
            );
        }
    }

    /// The delete is real, so it takes the same harness fence every
    /// other agent-hooks write does. `ROOST_TEST_MODE=1` without an
    /// explicit force leaves the file exactly where it is — the install
    /// engine's own guard never sees this file, so nothing else would
    /// stop it.
    /// A unique directory for a test socket, under `/tmp` rather than
    /// `temp_dir()`: macOS's `$TMPDIR` is long enough that a socket path
    /// under it overruns `SUN_LEN` (104 bytes) and `bind` refuses it.
    pub(crate) fn short_socket_dir(tag: &str) -> PathBuf {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let tag: String = tag.chars().take(12).collect();
        let dir = PathBuf::from("/tmp").join(format!(
            "rctl-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A unique scratch directory, the same way `session::tests` makes
    /// one: this crate has no tempdir dependency, and one test file is
    /// not a reason to take one.
    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "roostctl-legacy-test-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn the_legacy_delete_honours_the_harness_jail() {
        let dir = scratch("jail");
        let path = dir.join("claude-settings.json");
        let doc = legacy_document(
            "/usr/local/bin/roostctl",
            LEGACY_GENERATED_EVENT_SETS[1],
            |e| e.to_string(),
        );
        std::fs::write(&path, serde_json::to_string(&doc).unwrap()).unwrap();

        legacy_claude_uninstall_at(
            &path,
            Guard {
                test_mode: true,
                forced: false,
            },
        );
        assert!(path.exists(), "a jailed run deleted a real dotfile");

        legacy_claude_uninstall_at(
            &path,
            Guard {
                test_mode: true,
                forced: true,
            },
        );
        assert!(
            !path.exists(),
            "an explicitly forced run must still clean up"
        );
    }

    /// And a file that no longer matches survives a permitted run — the
    /// shape check, not the guard, is what stopped it.
    #[test]
    fn the_legacy_delete_leaves_a_hand_edited_file_alone() {
        let dir = scratch("hand-edited");
        let path = dir.join("claude-settings.json");
        let doc = legacy_document("/usr/local/bin/roostctl", &["Stop"], |e| e.to_string());
        std::fs::write(&path, serde_json::to_string(&doc).unwrap()).unwrap();

        legacy_claude_uninstall_at(&path, Guard::PERMITTED);
        assert!(path.exists(), "a trimmed file is not Roost's to delete");

        // Not even a file that is no longer JSON at all.
        std::fs::write(&path, "# my notes\n").unwrap();
        legacy_claude_uninstall_at(&path, Guard::PERMITTED);
        assert!(path.exists());
    }

    /// Every spelling a previously shipped `claude_install` wrote into
    /// `claude-settings.json` must still reach the same `roost-agent`
    /// arm as Claude's own `hook_event_name` — otherwise an
    /// already-installed settings file silently stops working the
    /// moment this binary is rebuilt.
    #[test]
    fn legacy_claude_install_spellings_reach_the_same_arm_as_canonical() {
        let payload = serde_json::json!({ "session_id": "s-1" });
        for (legacy, canonical) in [
            ("session-start", "SessionStart"),
            ("prompt-submit", "UserPromptSubmit"),
            ("notification", "Notification"),
            ("stop", "Stop"),
            ("session-end", "SessionEnd"),
        ] {
            let resolved = canonical_hook_event(legacy);
            assert_eq!(resolved, Some(canonical), "{legacy}");
            let via_legacy = claude_event_to_reports(resolved.unwrap(), &payload, 7);
            let via_canonical = claude_event_to_reports(canonical, &payload, 7);
            assert_eq!(via_legacy, via_canonical, "{legacy} vs {canonical}");
            assert!(
                !via_canonical.is_empty(),
                "{canonical} should map to a report"
            );
        }
    }

    // ------------------------------------------------------------------
    // Global `--json`, the error contract, and the target policy
    // ------------------------------------------------------------------

    /// Representative argv for every leaf verb — the least each needs to
    /// parse. [`every_verb_takes_json_before_and_after_itself`] fails when
    /// a verb is missing, so a new one cannot skip the global flag.
    const EVERY_VERB: &[&[&str]] = &[
        &["notify", "--title", "t"],
        &["set-title", "--title", "t"],
        &["identify"],
        &["wait", "--state", "idle"],
        &["events"],
        &["tab", "focus"],
        &["tab", "take-size"],
        &["tab", "send-file", "--tab", "7", "a.png"],
        &["tab", "list"],
        &["tab", "set-state", "--state", "idle"],
        &["tab", "clear-notification"],
        &["tab", "open", "--project-id", "1"],
        &["tab", "close"],
        &["tab", "send", "--bytes", "x"],
        &["tab", "resize", "--cols", "80", "--rows", "24"],
        &["tab", "dump"],
        &["tab", "memory"],
        &["tab", "reorder", "--project-id", "1", "--order", "1,2"],
        &["tab", "prompt", "--timeout", "5", "hello"],
        &[
            "tab",
            "report",
            "--source",
            "test-agent",
            "--session-id",
            "s1",
            "--claim",
        ],
        &["project", "list"],
        &["project", "create"],
        &["project", "ensure", "--name", "n"],
        &["project", "rename", "--id", "1", "--name", "n"],
        &["project", "delete", "--id", "1"],
        &["project", "reorder", "--order", "1,2"],
        &["open", "--project", "n"],
        &["palette", "open"],
        &["palette", "state"],
        &["palette", "query", "q"],
        &["palette", "activate", "new_tab"],
        &["palette", "dismiss"],
        &["palette", "present", "--items", "[]"],
        &["screenshot", "--out", "shot.png"],
        &["render-stats"],
        &["claude-hook", "Stop"],
        &["agent-hook", "claude"],
        &["agent", "ensure"],
        &["agent", "set", "claude"],
        &["agent", "install", "claude"],
        &["agent", "uninstall", "claude"],
        &["agent", "status"],
        &["claude", "install"],
        &["session", "start"],
        &["session", "stop"],
        &["session", "status"],
        &["cli", "install"],
        &["cli", "repair"],
        &["cli", "uninstall"],
        &["cli", "status"],
        &["host", "add", "--label", "l", "--target", "t"],
        &["host", "list"],
        &["host", "status"],
        &["host", "remove", "--id", "a"],
        &["host", "connect", "--id", "a"],
        &["host", "disconnect", "--id", "a"],
        &["rpc", "tab.list"],
        &["skill", "show"],
        &["skill", "install"],
        &["skill", "status"],
        &["skill", "uninstall"],
        &["schema"],
        &["doctor"],
    ];

    /// Every leaf verb as a user types it (`tab send`), with its clap
    /// command. A `hide`-marked subcommand is skipped at either level —
    /// it has no user-facing spelling for a reference page to document.
    /// None exists today; the filter is defensive for the day one does.
    fn leaf_verbs() -> Vec<(String, clap::Command)> {
        use clap::CommandFactory;
        let mut leaves = Vec::new();
        for sub in Args::command()
            .get_subcommands()
            .filter(|sub| !sub.is_hide_set())
        {
            if sub.has_subcommands() {
                for leaf in sub.get_subcommands().filter(|leaf| !leaf.is_hide_set()) {
                    leaves.push((
                        format!("{} {}", sub.get_name(), leaf.get_name()),
                        leaf.clone(),
                    ));
                }
            } else {
                leaves.push((sub.get_name().to_string(), sub.clone()));
            }
        }
        leaves
    }

    fn verb_name(argv: &[&str]) -> String {
        use clap::CommandFactory;
        let root = Args::command();
        let first = root.find_subcommand(argv[0]).expect("a verb");
        if first.has_subcommands() {
            format!("{} {}", argv[0], argv[1])
        } else {
            argv[0].to_string()
        }
    }

    fn parse(argv: &[&str]) -> Result<Args, clap::Error> {
        Args::try_parse_from(std::iter::once("roostctl").chain(argv.iter().copied()))
    }

    /// A propagated name declared twice panics when clap builds the
    /// command, which is at every startup — so this is the test that the
    /// per-verb `--json` flags are really gone.
    #[test]
    fn the_command_line_definition_is_well_formed() {
        use clap::CommandFactory;
        Args::command().debug_assert();
    }

    #[test]
    fn every_argument_has_help() {
        use clap::CommandFactory;
        fn blank(cmd: &clap::Command, path: &str, found: &mut Vec<String>) {
            for arg in cmd.get_arguments() {
                if arg
                    .get_help()
                    .is_none_or(|help| help.to_string().trim().is_empty())
                {
                    found.push(format!("{path} {}", arg.get_id()));
                }
            }
            for sub in cmd.get_subcommands() {
                blank(sub, &format!("{path} {}", sub.get_name()), found);
            }
        }
        let mut root = Args::command();
        root.build();
        let mut found = Vec::new();
        blank(&root, "roostctl", &mut found);
        assert!(found.is_empty(), "arguments with no help: {found:#?}");
    }

    #[test]
    fn every_verb_takes_json_before_and_after_itself() {
        let mut tabled: Vec<String> = EVERY_VERB.iter().map(|argv| verb_name(argv)).collect();
        tabled.sort();
        let mut leaves: Vec<String> = leaf_verbs().into_iter().map(|(name, _)| name).collect();
        leaves.sort();
        assert_eq!(
            tabled, leaves,
            "EVERY_VERB must name every leaf verb exactly once"
        );

        for argv in EVERY_VERB {
            let bare = parse(argv).unwrap_or_else(|e| panic!("{argv:?}: {e}"));
            assert!(!bare.json, "{argv:?}");

            let before: Vec<&str> = std::iter::once("--json")
                .chain(argv.iter().copied())
                .collect();
            let after: Vec<&str> = argv.iter().copied().chain(["--json"]).collect();
            for spelled in [before, after] {
                let args = parse(&spelled).unwrap_or_else(|e| panic!("{spelled:?}: {e}"));
                assert!(args.json, "{spelled:?}");
            }
        }
    }

    #[test]
    fn a_refused_command_line_reads_json_off_the_raw_argv() {
        let argv: Vec<OsString> = ["roostctl", "--json", "tab", "list", "--bogus"]
            .into_iter()
            .map(OsString::from)
            .collect();
        let error = Args::try_parse_from(&argv).expect_err("--bogus is refused");
        assert!(asks_for_json(&argv));
        let usage = CliError::from_clap(&error);
        assert_eq!(usage.code(), "usage");
        let rendered: serde_json::Value =
            serde_json::from_str(&usage.render(true)).expect("one JSON document");
        assert_eq!(rendered["error"]["code"], "usage");
        assert!(
            rendered["error"]["message"]
                .as_str()
                .is_some_and(|m| m.contains("--bogus")),
            "{rendered}"
        );
        assert_eq!(refuse_command_line(&error, &argv), 2);

        let plain: Vec<OsString> = ["roostctl", "tab", "list", "--bogus"]
            .into_iter()
            .map(OsString::from)
            .collect();
        assert!(!asks_for_json(&plain));

        // Past `--` the words are the command `tab open` runs.
        let separated: Vec<OsString> = ["roostctl", "tab", "open", "--", "jq", "--json"]
            .into_iter()
            .map(OsString::from)
            .collect();
        assert!(!asks_for_json(&separated));
    }

    /// A socket path in a fresh scratch directory that nothing listens on.
    fn nowhere(tag: &str) -> String {
        short_socket_dir(tag)
            .join("nothing.sock")
            .display()
            .to_string()
    }

    async fn run_argv(argv: &[&str], tab_env: Option<&str>) -> Result<i32, CliError> {
        run_argv_env(argv, tab_env, None).await
    }

    /// [`run_argv`] plus an injected `$PWD` — the `open` / `project
    /// ensure` `--cwd` default, tested the same way [`run_argv`] tests
    /// `ROOST_TAB_ID`: a parameter, never a real `chdir` or a dependency
    /// on the test runner's own working directory.
    async fn run_argv_env(
        argv: &[&str],
        tab_env: Option<&str>,
        cwd_env: Option<&str>,
    ) -> Result<i32, CliError> {
        run(
            parse(argv).unwrap_or_else(|e| panic!("{argv:?}: {e}")),
            tab_env,
            cwd_env,
            &Environment::default(),
        )
        .await
    }

    #[tokio::test]
    async fn no_ui_listening_is_a_connection_failure() {
        let socket = nowhere("no-ui");
        let error = run_argv(&["--socket", &socket, "tab", "list"], None)
            .await
            .expect_err("nothing is listening");
        assert!(matches!(error, CliError::Connection(_)), "{error:?}");
        assert_eq!(error.exit_code(), 1);
        assert!(error.message().contains(&socket), "{error:?}");
    }

    /// AC6: `schema`, like `skill`, is in the no-socket branch of `run` —
    /// it must succeed even against a socket path nothing listens on.
    #[tokio::test]
    async fn schema_runs_with_no_socket_reachable() {
        let socket = nowhere("schema");
        assert_eq!(
            run_argv(&["--socket", &socket, "schema"], None).await,
            Ok(0)
        );
    }

    /// A stand-in UI on a real socket. It answers each request through
    /// `answer` and records what it was asked, and how many connections
    /// it accepted, so a test can say what `roostctl` sent and whether it
    /// dialled at all.
    struct FakeUi {
        socket: String,
        requests: std::sync::Arc<std::sync::Mutex<Vec<(String, serde_json::Value)>>>,
        accepted: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    type Answer = Result<serde_json::Value, (&'static str, &'static str)>;

    /// The op [`FakeUi::connections`] sends: answered, never recorded, and
    /// its connection not counted.
    const FENCE: &str = "test.fence";

    impl FakeUi {
        fn start(tag: &str, answer: impl Fn(&str) -> Answer + Send + Sync + 'static) -> Self {
            Self::start_at(&short_socket_dir(tag).join("ui.sock"), answer)
        }

        fn start_at(
            socket: &Path,
            answer: impl Fn(&str) -> Answer + Send + Sync + 'static,
        ) -> Self {
            use roost_ipc::messages::{RawRequest, Response};
            use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

            let listener = tokio::net::UnixListener::bind(socket).expect("bind the fake UI");
            let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let seen = requests.clone();
            let accepted = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let counted = accepted.clone();
            let answer = std::sync::Arc::new(answer);
            tokio::spawn(async move {
                while let Ok((stream, _)) = listener.accept().await {
                    counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let counted = counted.clone();
                    let seen = seen.clone();
                    let answer = answer.clone();
                    tokio::spawn(async move {
                        let (read, mut write) = stream.into_split();
                        let mut lines = BufReader::new(read).lines();
                        while let Ok(Some(line)) = lines.next_line().await {
                            let request: RawRequest =
                                serde_json::from_str(&line).expect("a request frame");
                            let response = if request.op == FENCE {
                                counted.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                                Response::ok(request.id, serde_json::json!({}))
                            } else {
                                seen.lock()
                                    .unwrap()
                                    .push((request.op.clone(), request.params.clone()));
                                match answer(&request.op) {
                                    Ok(result) => Response::ok(request.id, result),
                                    Err((code, message)) => {
                                        Response::err(request.id, code, message)
                                    }
                                }
                            };
                            let mut frame = serde_json::to_vec(&response).unwrap();
                            frame.push(b'\n');
                            if write.write_all(&frame).await.is_err() {
                                return;
                            }
                        }
                    });
                }
            });
            Self {
                socket: socket.display().to_string(),
                requests,
                accepted,
            }
        }

        fn take(&self) -> Vec<(String, serde_json::Value)> {
            std::mem::take(&mut self.requests.lock().unwrap())
        }

        /// Connections accepted so far. Fenced by a round trip of its own,
        /// because a dial lands in the listen backlog before its accept
        /// runs: the fence queues behind every earlier dial, so once it is
        /// answered each of those has been counted.
        async fn connections(&self) -> usize {
            let mut fence = dial(Path::new(&self.socket))
                .await
                .expect("dial the fake UI");
            let _: serde_json::Value = fence
                .call(FENCE, serde_json::json!({}))
                .await
                .expect("the fence is answered");
            self.accepted.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    fn fake_identify(active_tab_id: i64) -> serde_json::Value {
        serde_json::json!({
            "socket_path": "/tmp/fake.sock",
            "pid": 1,
            "active_project_id": "1",
            "active_tab_id": active_tab_id.to_string(),
            "app_label": "Roost",
            "app_id": "test",
            "ui_version": "0",
            "protocol_version": 1,
        })
    }

    // ------------------------------------------------------------------
    // Plan 072 D3: a local session tab's `roostctl` talks to its window
    // ------------------------------------------------------------------

    /// A window on `session` whose local session is `owns`.
    fn window_owning(tag: &str, owns: &str) -> FakeUi {
        let owns = owns.to_string();
        FakeUi::start(tag, move |op| match op {
            ops::IDENTIFY => {
                let mut identify = fake_identify(7);
                identify["local_session_socket"] = owns.clone().into();
                Ok(identify)
            }
            _ => Ok(serde_json::json!({})),
        })
    }

    /// The socket a tab's `ROOST_SOCKET` names — a session, or an
    /// in-process window — answering `{}` to everything.
    fn tab_socket(tag: &str) -> FakeUi {
        FakeUi::start(tag, |_| Ok(serde_json::json!({})))
    }

    /// A window that accepts every connection and never answers.
    pub(crate) fn hung_window(tag: &str) -> (PathBuf, tokio::task::JoinHandle<()>) {
        let socket = short_socket_dir(tag).join("ui.sock");
        let listener = tokio::net::UnixListener::bind(&socket).expect("bind the hung window");
        let holding = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((stream, _)) = listener.accept().await {
                held.push(stream);
            }
        });
        (socket, holding)
    }

    /// A tab whose `ROOST_SOCKET` is `socket`, on a machine whose local
    /// session listens at `session`, with `windows` running.
    pub(crate) fn tab_env_of(socket: &str, session: &str, windows: &[&Path]) -> Environment {
        Environment {
            target: TargetEnv {
                socket: Some(socket.into()),
                profile: None,
            },
            windows: window::Windows::Given {
                session: PathBuf::from(session),
                sockets: windows.iter().map(|w| w.to_path_buf()).collect(),
            },
            opener: Default::default(),
        }
    }

    async fn run_in(argv: &[&str], environment: &Environment) -> Result<i32, CliError> {
        let args = parse(argv).unwrap_or_else(|e| panic!("{argv:?}: {e}"));
        tokio::time::timeout(
            Duration::from_secs(20),
            run(args, Some("7"), None, environment),
        )
        .await
        .expect("the verb never returned")
    }

    fn ops_of(fake: &FakeUi) -> Vec<String> {
        fake.take().into_iter().map(|(op, _)| op).collect()
    }

    /// #561: from inside a session tab, the verb reaches the window that
    /// owns the session, never the session itself or a window on another
    /// one — `rpc` and `identify` included.
    #[tokio::test]
    async fn in_a_session_tab_a_verb_goes_to_the_window_that_owns_the_session() {
        let session = tab_socket("d3-session");
        let owner = window_owning("d3-owner", &session.socket);
        let decoy = window_owning("d3-decoy", "/elsewhere/roost.sock");
        let environment = tab_env_of(
            &session.socket,
            &session.socket,
            &[Path::new(&decoy.socket), Path::new(&owner.socket)],
        );

        assert_eq!(run_in(&["tab", "focus"], &environment).await, Ok(0));
        assert_eq!(ops_of(&owner), [ops::IDENTIFY, ops::TAB_FOCUS]);
        assert_eq!(ops_of(&decoy), [ops::IDENTIFY]);

        assert_eq!(run_in(&["rpc", "app.activate"], &environment).await, Ok(0));
        assert_eq!(ops_of(&owner), [ops::IDENTIFY, "app.activate"]);
        assert_eq!(run_in(&["identify"], &environment).await, Ok(0));
        assert_eq!(ops_of(&owner), [ops::IDENTIFY, ops::IDENTIFY]);

        assert_eq!(ops_of(&decoy), [ops::IDENTIFY, ops::IDENTIFY]);
        assert_eq!(session.connections().await, 0);
    }

    /// A window that never answers claims nothing within its budget: with
    /// no other owner the verb stays on the session, and beside an owner it
    /// goes to the owner.
    #[tokio::test]
    async fn a_window_that_never_answers_is_passed_over() {
        let session = tab_socket("d3-hung-s");
        let (hung, holding) = hung_window("d3-hung-w");

        let alone = tab_env_of(&session.socket, &session.socket, &[&hung]);
        assert_eq!(run_in(&["tab", "focus"], &alone).await, Ok(0));
        assert_eq!(ops_of(&session), [ops::TAB_FOCUS]);

        let owner = window_owning("d3-hung-o", &session.socket);
        let beside = tab_env_of(
            &session.socket,
            &session.socket,
            &[&hung, Path::new(&owner.socket)],
        );
        assert_eq!(run_in(&["tab", "focus"], &beside).await, Ok(0));
        assert_eq!(ops_of(&owner), [ops::IDENTIFY, ops::TAB_FOCUS]);
        assert!(ops_of(&session).is_empty());
        holding.abort();
    }

    /// Two windows claiming one session is refused before any verb is
    /// sent, naming both, and neither the session nor a window acts.
    #[tokio::test]
    async fn two_windows_owning_the_session_is_a_usage_error() {
        let session = tab_socket("d3-two-s");
        let one = window_owning("d3-two-1", &session.socket);
        let two = window_owning("d3-two-2", &session.socket);
        let environment = tab_env_of(
            &session.socket,
            &session.socket,
            &[Path::new(&one.socket), Path::new(&two.socket)],
        );

        let error = run_in(&["tab", "focus"], &environment)
            .await
            .expect_err("two windows own it");
        assert_eq!((error.exit_code(), error.code()), (2, "usage"));
        assert!(
            error.message().contains(&one.socket) && error.message().contains(&two.socket),
            "{error:?}"
        );
        assert!(error.message().contains("pass --socket"), "{error:?}");
        assert_eq!(ops_of(&one), [ops::IDENTIFY]);
        assert_eq!(ops_of(&two), [ops::IDENTIFY]);
        assert_eq!(session.connections().await, 0);
    }

    /// A script that names its socket gets that socket: `--socket`, and
    /// `--target` beside `ROOST_SOCKET` (which the ladder still resolves to
    /// `ROOST_SOCKET`), are never redirected and ask no window anything.
    #[tokio::test]
    async fn a_named_target_is_never_redirected() {
        let session = tab_socket("d3-named-s");
        let owner = window_owning("d3-named-o", &session.socket);
        let from_tab = tab_env_of(
            &session.socket,
            &session.socket,
            &[Path::new(&owner.socket)],
        );
        let outside = Environment {
            target: TargetEnv::default(),
            ..from_tab.clone()
        };

        for (argv, environment) in [
            (&["--socket", &session.socket, "tab", "focus"][..], &outside),
            (
                &["--socket", &session.socket, "tab", "focus"][..],
                &from_tab,
            ),
            (&["--target", "session", "tab", "focus"][..], &from_tab),
            (&["--target", "iced", "tab", "focus"][..], &from_tab),
        ] {
            assert_eq!(run_in(argv, environment).await, Ok(0), "{argv:?}");
            assert_eq!(ops_of(&session), [ops::TAB_FOCUS], "{argv:?}");
        }
        assert_eq!(owner.connections().await, 0);
    }

    /// An in-process tab's `ROOST_SOCKET` is its window's own socket, not
    /// the local session's, so it costs a string compare and nothing else.
    #[tokio::test]
    async fn an_in_process_tab_never_asks_a_window() {
        let in_process = tab_socket("d3-inproc-ui");
        let session = tab_socket("d3-inproc-s");
        let owner = window_owning("d3-inproc-o", &session.socket);
        let environment = tab_env_of(
            &in_process.socket,
            &session.socket,
            &[Path::new(&owner.socket)],
        );

        assert_eq!(run_in(&["tab", "focus"], &environment).await, Ok(0));
        assert_eq!(ops_of(&in_process), [ops::TAB_FOCUS]);
        assert_eq!(owner.connections().await, 0);
        assert_eq!(session.connections().await, 0);
    }

    /// `events` and `wait` stay on the session and ask no window.
    #[tokio::test]
    async fn the_stream_verbs_stay_on_the_session() {
        use crate::events::fake::{Fake, Phase};

        let session = Fake::session("d3-stream-s");
        let owner = window_owning("d3-stream-o", &session.socket());
        let environment = tab_env_of(
            &session.socket(),
            &session.socket(),
            &[Path::new(&owner.socket)],
        );

        assert_eq!(
            run_in(
                &["wait", "--state", "running", "--timeout", "10"],
                &environment
            )
            .await,
            Ok(0)
        );
        session.hook(|world, op, phase| {
            if op == "events.subscribe" && phase == Phase::After {
                world.end_streams(Some(&serde_json::json!({
                    "event": "session.stopping", "data": { "reason": "stop" }
                })));
            }
        });
        assert_eq!(run_in(&["events"], &environment).await, Ok(0));
        assert_eq!(owner.connections().await, 0);
        assert_eq!(session.with(|world| world.count("events.subscribe")), 2);
    }

    /// The hooks report to the socket the tab named even when a window
    /// owns it.
    #[tokio::test]
    async fn the_hooks_report_to_the_session_a_window_owns() {
        let session = tab_socket("d3-hook-s");
        let owner = window_owning("d3-hook-o", &session.socket);
        let environment = tab_env_of(
            &session.socket,
            &session.socket,
            &[Path::new(&owner.socket)],
        );
        let selector = TargetSelector::default();
        let payload =
            br#"{"hook_event_name":"SessionStart","session_id":"s-1","source":"startup"}"#;

        run_agent_hook("claude", &selector, &environment.target, Some("7"), payload).await;
        run_claude_hook(
            "SessionStart",
            &selector,
            &environment.target,
            Some("7"),
            payload,
        )
        .await;

        let reported = ops_of(&session);
        assert!(
            reported.len() >= 2 && reported.iter().all(|op| op == ops::TAB_AGENT_REPORT),
            "{reported:?}"
        );
        assert_eq!(owner.connections().await, 0);
    }

    /// Which verbs follow a session tab's socket to its window: all but
    /// the three that read the session's stream.
    #[test]
    fn every_verb_but_the_stream_ones_follows_the_window() {
        for argv in [
            &["events"][..],
            &["wait", "--state", "idle"],
            &["tab", "prompt", "--tab", "7", "--timeout", "5", "hi"],
        ] {
            let args = parse(argv).unwrap_or_else(|e| panic!("{argv:?}: {e}"));
            assert!(!follows_window(&args.command), "{argv:?}");
        }
        for argv in [
            &["identify"][..],
            &["rpc", "identify"],
            &["palette", "state"],
            &["screenshot"],
            &["tab", "focus"],
            &["tab", "open", "--project-id", "1"],
            &["open", "--project", "x"],
            &["tab", "dump"],
            &["host", "list"],
        ] {
            let args = parse(argv).unwrap_or_else(|e| panic!("{argv:?}: {e}"));
            assert!(follows_window(&args.command), "{argv:?}");
        }
    }

    #[tokio::test]
    async fn a_server_refusal_reaches_the_caller_verbatim() {
        let ui = FakeUi::start("server-refusal", |_| Err(("not-found", "no tab 7")));
        let error = run_argv(
            &["--socket", &ui.socket, "tab", "close", "--tab", "7"],
            None,
        )
        .await
        .expect_err("the server refused");
        assert_eq!(
            error,
            CliError::Server {
                code: "not-found".into(),
                message: "no tab 7".into()
            }
        );
        assert_eq!(error.exit_code(), 1);
    }

    #[tokio::test]
    async fn a_wait_that_never_holds_times_out_with_exit_4() {
        let ui = crate::events::fake::Fake::ui("wait-timeout");
        ui.with(|world| world.tabs.clear());
        let error = run_argv(
            &[
                "--socket",
                &ui.socket(),
                "wait",
                "--tab",
                "7",
                "--state",
                "idle",
                "--timeout",
                "0",
            ],
            None,
        )
        .await
        .expect_err("tab 7 never appears");
        assert!(matches!(error, CliError::Timeout(_)), "{error:?}");
        assert_eq!(error.exit_code(), 4);
        assert_eq!(error.code(), "timeout");
    }

    fn verb_argv(verb: &str) -> Vec<&'static str> {
        EVERY_VERB
            .iter()
            .find(|argv| verb_name(argv) == verb)
            .unwrap_or_else(|| panic!("{verb} has no argv in EVERY_VERB"))
            .to_vec()
    }

    /// Refused against a socket nothing listens on, so a verb that dialled
    /// before checking its tab would fail `connection`, never `usage`.
    #[tokio::test]
    async fn a_mutating_verb_with_no_tab_refuses_before_dialling() {
        let socket = nowhere("refuse");
        for verb in MUTATING_TAB_VERBS {
            let argv: Vec<&str> = ["--socket", socket.as_str()]
                .into_iter()
                .chain(verb_argv(verb))
                .collect();
            for unset in [None, Some("")] {
                let refused = run_argv(&argv, unset).await.expect_err(verb);
                assert_eq!(refused, CliError::Usage(NO_TAB.into()), "{verb} {unset:?}");
                assert_eq!(refused.exit_code(), 2);
            }
        }
    }

    /// Table-driven: every existing mutating verb answers `{}`, and
    /// `tab report` — the one whose reply is a real `TabAgentReportResult`,
    /// not an empty ack — answers that shape instead, on the same fake
    /// UI and the same `tab_id`/no-`identify` assertions.
    ///
    /// `tab prompt` is excluded by name: it is a compound verb —
    /// subscribe, two writes, then a wait on the stream — so it dials
    /// twice, calls `identify` to resolve the stream, and sends two
    /// `tab.write`s per run, none of which this table's one-call shape
    /// can express. It gets its own equivalent in
    /// [`tab_prompt_writes_to_roost_tab_id_or_the_flag`].
    #[tokio::test]
    async fn roost_tab_id_or_the_flag_satisfies_a_mutating_verb() {
        let ui = FakeUi::start("satisfied", |op| {
            if op == ops::TAB_AGENT_REPORT {
                Ok(fake_tab_agent_report_result(true, "inactive", None))
            } else {
                Ok(serde_json::json!({}))
            }
        });
        for verb in MUTATING_TAB_VERBS
            .iter()
            .filter(|verb| **verb != "tab prompt")
        {
            let argv: Vec<&str> = ["--socket", ui.socket.as_str()]
                .into_iter()
                .chain(verb_argv(verb))
                .collect();
            assert_eq!(run_argv(&argv, Some("7")).await, Ok(0), "{verb}");
            let flagged: Vec<&str> = argv.iter().copied().chain(["--tab", "8"]).collect();
            assert_eq!(run_argv(&flagged, Some("7")).await, Ok(0), "{verb}");

            let sent = ui.take();
            let tab_ids: Vec<&serde_json::Value> =
                sent.iter().map(|(_, params)| &params["tab_id"]).collect();
            assert_eq!(tab_ids, ["7", "8"], "{verb}: {sent:?}");
            assert!(
                sent.iter().all(|(op, _)| op != ops::IDENTIFY),
                "{verb} asked for the active tab: {sent:?}"
            );
        }
    }

    #[tokio::test]
    async fn an_unusable_roost_tab_id_is_usage() {
        let socket = nowhere("bad-env");
        for argv in [
            vec!["--socket", socket.as_str(), "tab", "close"],
            vec!["--socket", socket.as_str(), "tab", "focus"],
        ] {
            for raw in ["seven", "0", "-3"] {
                let refused = run_argv(&argv, Some(raw)).await.expect_err("refused");
                assert_eq!(
                    refused,
                    CliError::Usage(format!("ROOST_TAB_ID={raw} is not a tab id")),
                    "{argv:?}"
                );
            }
        }
    }

    /// The verbs whose `--tab` is a [`LocalTab`].
    const LOCAL_TAB_VERBS: &[&str] = &[
        "notify",
        "set-title",
        "doctor",
        "tab set-state",
        "tab clear-notification",
        "tab close",
        "tab send",
        "tab resize",
        "tab report",
    ];

    fn host_refusal(verb: &str, host: &str) -> String {
        format!(
            "{verb} acts on a local tab, so it cannot take the host tab {host}; pass a bare tab id"
        )
    }

    /// What `main` does with a command line: clap's refusal through
    /// [`CliError::from_clap`], else [`run`].
    async fn command_line(argv: &[&str], tab_env: Option<&str>) -> Result<i32, CliError> {
        match parse(argv) {
            Ok(args) => run(args, tab_env, None, &Environment::default()).await,
            Err(error) => Err(CliError::from_clap(&error)),
        }
    }

    /// A local-only `--tab` parses everything but a host ref as clap's own
    /// `i64` parser does — to the same id, or to the same refusal — and
    /// refuses a host ref, canonical or not, by name, keeping the verb's
    /// Usage block. Exactly the nine verbs do.
    #[test]
    fn a_local_only_tab_parses_as_i64_did_and_refuses_a_host_ref_by_name() {
        use clap::CommandFactory;
        fn leaf(matches: &clap::ArgMatches) -> &clap::ArgMatches {
            matches.subcommand().map_or(matches, |(_, sub)| leaf(sub))
        }
        fn first_line(error: &clap::Error) -> String {
            let usage = CliError::from_clap(error);
            usage
                .message()
                .lines()
                .next()
                .unwrap_or_default()
                .to_string()
        }
        let i64_tab = clap::Command::new("roostctl").arg(
            clap::Arg::new("tab")
                .long("tab")
                .value_name("TAB")
                .value_parser(clap::value_parser!(i64)),
        );

        for verb in LOCAL_TAB_VERBS {
            let base = verb_argv(verb);
            for value in [
                "7",
                "0",
                "-3",
                "007",
                "+7",
                "seven",
                "",
                "1.5",
                "9223372036854775808",
            ] {
                let joined = format!("--tab={value}");
                for spelled in [vec![joined.as_str()], vec!["--tab", value]] {
                    let argv: Vec<&str> = std::iter::once("roostctl")
                        .chain(base.iter().copied())
                        .chain(spelled.iter().copied())
                        .collect();
                    let ours = Args::command().try_get_matches_from(&argv);
                    let theirs = i64_tab
                        .clone()
                        .try_get_matches_from(std::iter::once("roostctl").chain(spelled));
                    match (&ours, &theirs) {
                        (Ok(ours), Ok(theirs)) => assert_eq!(
                            leaf(ours).get_one::<i64>("tab"),
                            theirs.get_one::<i64>("tab"),
                            "{argv:?}"
                        ),
                        (Err(ours), Err(theirs)) => {
                            assert_eq!(ours.kind(), theirs.kind(), "{argv:?}");
                            assert_eq!(first_line(ours), first_line(theirs), "{argv:?}");
                        }
                        _ => panic!("{argv:?}: {ours:?} where i64 gave {theirs:?}"),
                    }
                }
            }
            for host in ["h1.7", "H1.7", "h1."] {
                let argv: Vec<&str> = base.iter().copied().chain(["--tab", host]).collect();
                let refused = CliError::from_clap(&parse(&argv).expect_err(host));
                assert_eq!(
                    (refused.exit_code(), refused.code()),
                    (2, "usage"),
                    "{argv:?}"
                );
                let message = refused.message();
                assert!(
                    message.starts_with(&format!("{}\n", host_refusal(verb, host))),
                    "{message}"
                );
                assert!(
                    message.contains(&format!("Usage: roostctl {verb} ")),
                    "{message}"
                );
            }
        }

        let mut refusing: Vec<String> = leaf_verbs()
            .into_iter()
            .map(|(name, _)| name)
            .filter(|name| {
                let argv: Vec<&str> = verb_argv(name)
                    .into_iter()
                    .chain(["--tab", "h1.7"])
                    .collect();
                parse(&argv).is_err_and(|error| first_line(&error) == host_refusal(name, "h1.7"))
            })
            .collect();
        refusing.sort();
        let mut nine = LOCAL_TAB_VERBS.to_vec();
        nine.sort_unstable();
        assert_eq!(refusing, nine);
    }

    /// The same refusals on `main`'s path — plus `ROOST_TAB_ID=h1.7` with
    /// no flag, refused as it always was — are `usage`, exit 2, and dial
    /// nothing; every id that parses reaches the server as that id. The
    /// host-capable `tab focus`, `tab dump` and `tab send-file` still take
    /// `h1.7`.
    #[tokio::test]
    async fn a_local_only_tab_refuses_before_dialling_and_sends_what_parses() {
        let ui = FakeUi::start("local-tab", |op| match op {
            ops::TAB_AGENT_REPORT => Ok(fake_tab_agent_report_result(true, "inactive", None)),
            ops::TAB_DUMP => Ok(serde_json::json!({"cols": 80, "rows": 1, "rows_text": [""]})),
            ops::TAB_SEND_FILE => {
                Ok(serde_json::json!({"pasted": "p", "uploads": [], "skipped": []}))
            }
            _ => Ok(serde_json::json!({})),
        });
        let socket = ["--socket", ui.socket.as_str()];

        for verb in LOCAL_TAB_VERBS {
            let base: Vec<&str> = socket.into_iter().chain(verb_argv(verb)).collect();
            let dialled = ui.connections().await;
            for value in ["h1.7", "H1.7", "h1.", "seven"] {
                let argv: Vec<&str> = base.iter().copied().chain(["--tab", value]).collect();
                let refused = command_line(&argv, None).await.expect_err(value);
                assert_eq!(
                    (refused.exit_code(), refused.code()),
                    (2, "usage"),
                    "{argv:?}"
                );
            }
            // `doctor` reads `ROOST_TAB_ID` itself, and would diagnose this
            // machine for real past its parse.
            if *verb == "doctor" {
                assert_eq!(ui.connections().await, dialled, "{verb} dialled");
                continue;
            }
            assert_eq!(
                command_line(&base, Some("h1.7")).await,
                Err(CliError::Usage("ROOST_TAB_ID=h1.7 is not a tab id".into())),
                "{verb}"
            );
            assert_eq!(ui.connections().await, dialled, "{verb} dialled");

            for (value, sent) in [
                ("7", "7"),
                ("0", "0"),
                ("-3", "-3"),
                ("007", "7"),
                ("+7", "7"),
            ] {
                let flag = format!("--tab={value}");
                let argv: Vec<&str> = base.iter().copied().chain([flag.as_str()]).collect();
                assert_eq!(command_line(&argv, None).await, Ok(0), "{argv:?}");
                let requests = ui.take();
                assert_eq!(requests.len(), 1, "{argv:?}: {requests:?}");
                assert_eq!(requests[0].1["tab_id"], sent, "{argv:?}");
            }
        }

        let exe = std::env::current_exe().expect("the test binary is a real file");
        let exe = exe.to_str().expect("a UTF-8 path");
        for (argv, op, field) in [
            (
                vec!["tab", "focus", "--tab", "h1.7"],
                ops::TAB_FOCUS,
                "tab_id",
            ),
            (
                vec!["tab", "dump", "--tab", "h1.7"],
                ops::TAB_DUMP,
                "tab_id",
            ),
            (
                vec!["tab", "send-file", "--tab", "h1.7", exe],
                ops::TAB_SEND_FILE,
                "tab",
            ),
        ] {
            let argv: Vec<&str> = socket.into_iter().chain(argv).collect();
            assert_eq!(command_line(&argv, None).await, Ok(0), "{argv:?}");
            let requests = ui.take();
            assert_eq!(requests.len(), 1, "{argv:?}: {requests:?}");
            assert_eq!(
                (requests[0].0.as_str(), &requests[0].1[field]),
                (op, &serde_json::json!("h1.7")),
                "{argv:?}"
            );
        }
    }

    #[tokio::test]
    async fn the_read_only_verbs_fall_back_to_the_active_tab() {
        let ui = FakeUi::start("fallback", |op| match op {
            "identify" => Ok(fake_identify(5)),
            "tab.dump" => Ok(serde_json::json!({"cols": 80, "rows": 1, "rows_text": [""]})),
            _ => Err(("unknown-op", "not faked")),
        });

        assert_eq!(
            run_argv(&["--socket", &ui.socket, "tab", "dump"], None).await,
            Ok(0)
        );
        let sent = ui.take();
        assert_eq!(sent[0].0, ops::IDENTIFY, "{sent:?}");
        assert_eq!(
            (sent[1].0.as_str(), &sent[1].1["tab_id"]),
            (ops::TAB_DUMP, &"5".into())
        );

        let streaming = crate::events::fake::Fake::ui("fallback-wait");
        streaming.with(|world| world.identify["active_tab_id"] = serde_json::json!("5"));
        assert_eq!(
            run_argv(
                &[
                    "--socket",
                    &streaming.socket(),
                    "wait",
                    "--gone",
                    "--timeout",
                    "0"
                ],
                None
            )
            .await,
            Ok(0),
            "tab 5, the active tab, is not in the snapshot"
        );
        assert_eq!(
            streaming.with(|world| world.ops()[0].to_string()),
            ops::IDENTIFY
        );

        // `ROOST_TAB_ID` still comes before the active tab.
        assert_eq!(
            run_argv(&["--socket", &ui.socket, "tab", "dump"], Some("9")).await,
            Ok(0)
        );
        let sent = ui.take();
        assert_eq!(sent.len(), 2, "{sent:?}");
        assert_eq!(sent[1].1["tab_id"], "9");
    }

    /// `tab dump` of a bare id — named, from `ROOST_TAB_ID`, or the active
    /// tab — goes, with that id, to `identify.local_session_socket` when
    /// the UI names one, and to the UI socket when it does not. An
    /// `h<host>.<id>` stays on the UI either way.
    #[tokio::test]
    async fn tab_dump_reads_a_bare_id_off_the_session_the_ui_names() {
        fn dumped(op: &str) -> Answer {
            match op {
                "tab.dump" => Ok(serde_json::json!({"cols": 80, "rows": 1, "rows_text": [""]})),
                _ => Err(("unknown-op", "not faked")),
            }
        }
        let asked = |tab_id: &str| {
            vec![(
                ops::TAB_DUMP.to_string(),
                serde_json::json!({ "tab_id": tab_id }),
            )]
        };
        let session = FakeUi::start("dump-session", dumped);
        let session_socket = session.socket.clone();
        let on_session = FakeUi::start("dump-session-ui", move |op| match op {
            "identify" => {
                let mut identify = fake_identify(5);
                identify["local_session_socket"] = serde_json::json!(session_socket);
                Ok(identify)
            }
            other => dumped(other),
        });
        let in_process = FakeUi::start("dump-in-process-ui", |op| match op {
            "identify" => Ok(fake_identify(5)),
            other => dumped(other),
        });

        for (tab, tab_env, tab_id) in [
            (Some("7"), None, "7"),
            (None, Some("9"), "9"),
            (None, None, "5"),
        ] {
            for ui in [&on_session, &in_process] {
                let mut argv = vec!["--socket", ui.socket.as_str(), "tab", "dump"];
                argv.extend(tab.map(|tab| ["--tab", tab]).into_iter().flatten());
                assert_eq!(
                    run_argv(&argv, tab_env).await,
                    Ok(0),
                    "{argv:?} {tab_env:?}"
                );
            }
            let sent = on_session.take();
            let named: Vec<&str> = sent.iter().map(|(op, _)| op.as_str()).collect();
            assert_eq!(named, [ops::IDENTIFY], "{tab:?} {tab_env:?}");
            assert_eq!(session.take(), asked(tab_id), "{tab:?} {tab_env:?}");
            let sent = in_process.take();
            assert_eq!(sent.first().map(|(op, _)| op.as_str()), Some(ops::IDENTIFY));
            assert_eq!(sent[1..], asked(tab_id), "{tab:?} {tab_env:?}");
        }

        assert_eq!(
            run_argv(
                &[
                    "--socket",
                    &on_session.socket,
                    "tab",
                    "dump",
                    "--tab",
                    "h1.7"
                ],
                None
            )
            .await,
            Ok(0)
        );
        assert_eq!(on_session.take(), asked("h1.7"));
        assert!(session.take().is_empty());
    }

    // ------------------------------------------------------------------
    // `open` / `project ensure` (plan 066 §3.2)
    // ------------------------------------------------------------------

    /// `identify` with a backend switch reported in progress.
    fn fake_identify_mid_switch() -> serde_json::Value {
        let mut identity = fake_identify(0);
        identity["local_backend_switch"] = serde_json::json!("attach_remote");
        identity
    }

    fn fake_project(id: i64, cwd: &str) -> serde_json::Value {
        serde_json::json!({
            "id": id.to_string(),
            "name": "proj",
            "cwd": cwd,
            "position": 0,
            "created_at": 0,
        })
    }

    fn fake_project_ensure_result() -> serde_json::Value {
        serde_json::json!({"project": fake_project(42, "/ensured/cwd"), "created": true})
    }

    fn fake_tab(id: i64, project_id: i64) -> serde_json::Value {
        serde_json::json!({
            "id": id.to_string(),
            "project_id": project_id.to_string(),
            "title": "roostctl",
            "cwd": "/ensured/cwd",
            "state": "none",
            "has_notification": false,
            "is_active": false,
            "user_titled": false,
            "position": 0,
            "created_at": 0,
            "last_active": 0,
            "hook_active": false,
        })
    }

    fn fake_tab_open_result() -> serde_json::Value {
        serde_json::json!({"tab": fake_tab(99, 42)})
    }

    /// A `tab.agent_report` reply: `accepted` plus a full `Tab` (the op
    /// always returns the post-report tab, win or lose — see
    /// `TabAgentReportResult`). `ownership` fills the tab's `ownership`
    /// field when given, and leaves it absent (no owner) otherwise.
    fn fake_tab_agent_report_result(
        accepted: bool,
        lifecycle: &str,
        ownership: Option<(&str, &str)>,
    ) -> serde_json::Value {
        let mut tab = fake_tab(7, 1);
        tab["agent_lifecycle"] = serde_json::json!(lifecycle);
        if let Some((source, session_id)) = ownership {
            tab["ownership"] = serde_json::json!({
                "source": source,
                "session_id": session_id,
                "last_event_at": 0,
                "detail": "",
                "metadata": {},
            });
        }
        serde_json::json!({ "accepted": accepted, "tab": tab })
    }

    // ------------------------------------------------------------------
    // `tab report` (plan 067 §3.7)
    // ------------------------------------------------------------------

    /// The base argv every `tab report` test starts from: a non-reserved
    /// source, a session id, and `--claim` (overridden per test).
    fn report_argv(socket: &str) -> Vec<&str> {
        vec![
            "--socket",
            socket,
            "tab",
            "report",
            "--tab",
            "7",
            "--source",
            "custom-agent",
            "--session-id",
            "s-1",
            "--claim",
        ]
    }

    #[tokio::test]
    async fn tab_report_sends_the_exact_params_for_claim_preserve_and_release() {
        for (flag, action) in [
            ("--claim", "claim"),
            ("--preserve", "preserve"),
            ("--release", "release"),
        ] {
            let ui = FakeUi::start("report-wire", |_| {
                Ok(fake_tab_agent_report_result(true, "inactive", None))
            });
            let argv = [
                "--socket",
                ui.socket.as_str(),
                "tab",
                "report",
                "--tab",
                "7",
                "--source",
                "custom-agent",
                "--session-id",
                "s-1",
                flag,
                "--lifecycle",
                "working",
                "--attention",
                "set",
                "--severity",
                "warn",
                "--title",
                "t",
                "--body",
                "b",
                "--detail",
                "d",
                "--metadata",
                "k1=v1",
                "--metadata",
                "k2=v2",
            ];
            assert_eq!(run_argv(&argv, None).await, Ok(0), "{flag}");
            let sent = ui.take();
            assert_eq!(sent.len(), 1, "{flag}: {sent:?}");
            let (op, params) = &sent[0];
            assert_eq!(op, ops::TAB_AGENT_REPORT, "{flag}");
            assert_eq!(
                params,
                &serde_json::json!({
                    "tab_id": "7",
                    "source": "custom-agent",
                    "session_id": "s-1",
                    "ownership_action": action,
                    "lifecycle": "working",
                    "attention": "set",
                    "severity": "warn",
                    "title": "t",
                    "body": "b",
                    "detail": "d",
                    "metadata": {"k1": "v1", "k2": "v2"},
                }),
                "{flag}"
            );
        }
    }

    #[tokio::test]
    async fn tab_report_sends_lifecycle_if_only_when_given() {
        let ui = FakeUi::start("report-if", |_| {
            Ok(fake_tab_agent_report_result(true, "inactive", None))
        });

        assert_eq!(run_argv(&report_argv(&ui.socket), None).await, Ok(0));
        let sent = ui.take();
        assert!(
            !sent[0].1.as_object().unwrap().contains_key("lifecycle_if"),
            "{:?}",
            sent
        );

        let mut with_if = report_argv(&ui.socket);
        with_if.extend(["--if", "working", "--if", "waiting"]);
        assert_eq!(run_argv(&with_if, None).await, Ok(0));
        let sent = ui.take();
        assert_eq!(
            sent[0].1["lifecycle_if"],
            serde_json::json!(["working", "waiting"])
        );
    }

    /// The reserved list is `roost_agent::ALL_AGENTS` plus
    /// `SOURCE_MANUAL`/`SOURCE_LEGACY`, read from those constants — not
    /// a second list. One agent source plus `SOURCE_MANUAL` stand in for
    /// the whole inventory here.
    #[tokio::test]
    async fn tab_report_refuses_a_reserved_source() {
        let socket = nowhere("report-reserved");
        for source in [
            roost_agent::ALL_AGENTS[0].source(),
            roost_ipc::agent::SOURCE_MANUAL,
        ] {
            let mut argv = report_argv(&socket);
            *argv.iter_mut().find(|a| **a == "custom-agent").unwrap() = source;
            let error = run_argv(&argv, None).await.expect_err(source);
            assert!(matches!(error, CliError::Usage(_)), "{source}: {error:?}");
            assert_eq!(error.exit_code(), 2, "{source}");
        }
    }

    #[tokio::test]
    async fn tab_report_refuses_an_empty_source() {
        let socket = nowhere("report-empty-source");
        let mut argv = report_argv(&socket);
        *argv.iter_mut().find(|a| **a == "custom-agent").unwrap() = "";
        let error = run_argv(&argv, None).await.expect_err("empty source");
        assert_eq!(error.exit_code(), 2, "{error:?}");
    }

    #[tokio::test]
    async fn tab_report_attention_set_requires_title_and_body() {
        let socket = nowhere("report-set-needs");
        let mut base = report_argv(&socket);
        base.extend(["--attention", "set"]);

        let mut without_title = base.clone();
        without_title.extend(["--body", "b"]);
        let error = run_argv(&without_title, None).await.expect_err("no title");
        assert_eq!(error.exit_code(), 2, "{error:?}");

        let mut without_body = base.clone();
        without_body.extend(["--title", "t"]);
        let error = run_argv(&without_body, None).await.expect_err("no body");
        assert_eq!(error.exit_code(), 2, "{error:?}");
    }

    #[tokio::test]
    async fn tab_report_refuses_bad_metadata() {
        let socket = nowhere("report-bad-metadata");
        let base = report_argv(&socket);

        let mut no_equals = base.clone();
        no_equals.extend(["--metadata", "novalue"]);
        let error = run_argv(&no_equals, None).await.expect_err("no =");
        assert_eq!(error.exit_code(), 2, "{error:?}");

        let mut empty_key = base.clone();
        empty_key.extend(["--metadata", "=v"]);
        let error = run_argv(&empty_key, None).await.expect_err("empty key");
        assert_eq!(error.exit_code(), 2, "{error:?}");

        let mut repeated = base.clone();
        repeated.extend(["--metadata", "k=1", "--metadata", "k=2"]);
        let error = run_argv(&repeated, None).await.expect_err("repeated key");
        assert_eq!(error.exit_code(), 2, "{error:?}");
    }

    #[tokio::test]
    async fn tab_report_exits_zero_when_the_server_does_not_accept_the_report() {
        for ownership in [None, Some(("claude", "sess-1"))] {
            let ui = FakeUi::start("report-not-accepted", move |_| {
                Ok(fake_tab_agent_report_result(false, "working", ownership))
            });
            assert_eq!(
                run_argv(&report_argv(&ui.socket), None).await,
                Ok(0),
                "{ownership:?}"
            );
        }
    }

    /// The two human lines `run_on_ui` prints verbatim — pinned directly
    /// since nothing in this file captures real stdout. `accepted: true`
    /// names the **returned** lifecycle, e.g. what `release` forces to
    /// `inactive` even with no `--lifecycle` on the command line.
    #[test]
    fn tab_report_human_lines() {
        let accepted: roost_ipc::messages::Tab = serde_json::from_value(
            fake_tab_agent_report_result(true, "inactive", None)["tab"].clone(),
        )
        .unwrap();
        assert_eq!(
            report::accepted_line(7, &accepted),
            "reported: tab 7 inactive"
        );

        let owned: roost_ipc::messages::Tab = serde_json::from_value(
            fake_tab_agent_report_result(false, "working", Some(("claude", "sess-1")))["tab"]
                .clone(),
        )
        .unwrap();
        assert_eq!(
            report::not_accepted_line(7, &owned),
            "not accepted: tab 7 is owned by claude/sess-1"
        );

        let unowned: roost_ipc::messages::Tab = serde_json::from_value(
            fake_tab_agent_report_result(false, "working", None)["tab"].clone(),
        )
        .unwrap();
        assert_eq!(
            report::not_accepted_line(7, &unowned),
            "not accepted: tab 7 has no owner"
        );
    }

    fn answer_ensure_and_open(op: &str) -> Result<serde_json::Value, (&'static str, &'static str)> {
        match op {
            "identify" => Ok(fake_identify(0)),
            "project.ensure" => Ok(fake_project_ensure_result()),
            "tab.open" => Ok(fake_tab_open_result()),
            "tab.focus" => Ok(serde_json::json!({})),
            _ => Err(("unknown-op", "not faked")),
        }
    }

    #[test]
    fn open_argv_parses_the_project_command_and_json_either_side() {
        let parsed = parse(&["open", "--project", "X", "--", "cmd", "a", "b"]).expect("parses");
        match parsed.command {
            Cmd::Open {
                project,
                argv,
                hold,
                focus,
                ..
            } => {
                assert_eq!(project, "X");
                assert_eq!(argv, vec!["cmd", "a", "b"]);
                assert!(!hold);
                assert!(!focus);
            }
            other => panic!("{other:?}"),
        }

        for spelled in [
            vec!["--json", "open", "--project", "X"],
            vec!["open", "--project", "X", "--json"],
        ] {
            let args = parse(&spelled).unwrap_or_else(|e| panic!("{spelled:?}: {e}"));
            assert!(args.json, "{spelled:?}");
            assert!(matches!(args.command, Cmd::Open { .. }), "{spelled:?}");
        }
    }

    #[test]
    fn project_ensure_argv_parses() {
        let parsed = parse(&["project", "ensure", "--name", "X"]).expect("parses");
        match parsed.command {
            Cmd::Project(ProjectCmd::Ensure { name, cwd }) => {
                assert_eq!(name, "X");
                assert_eq!(cwd, None);
            }
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn open_and_project_ensure_default_cwd_to_the_injected_pwd() {
        let ui = FakeUi::start("cwd-default", answer_ensure_and_open);

        assert_eq!(
            run_argv_env(
                &["--socket", &ui.socket, "project", "ensure", "--name", "proj"],
                None,
                Some("/injected/pwd"),
            )
            .await,
            Ok(0)
        );
        let sent = ui.take();
        assert_eq!(sent[0].0, ops::PROJECT_ENSURE, "{sent:?}");
        assert_eq!(sent[0].1["cwd"], "/injected/pwd", "{sent:?}");

        assert_eq!(
            run_argv_env(
                &["--socket", &ui.socket, "open", "--project", "proj"],
                None,
                Some("/injected/pwd"),
            )
            .await,
            Ok(0)
        );
        let sent = ui.take();
        assert_eq!(
            (sent[1].0.as_str(), &sent[1].1["cwd"]),
            (ops::PROJECT_ENSURE, &"/injected/pwd".into())
        );
        assert_eq!(
            (sent[2].0.as_str(), &sent[2].1["cwd"]),
            (ops::TAB_OPEN, &"/injected/pwd".into())
        );
    }

    #[tokio::test]
    async fn open_sequences_ensure_then_tab_open_and_focuses_only_with_the_flag() {
        let ui = FakeUi::start("open-sequence", answer_ensure_and_open);

        assert_eq!(
            run_argv_env(
                &[
                    "--socket",
                    &ui.socket,
                    "open",
                    "--project",
                    "proj",
                    "--cwd",
                    "/ensured/cwd",
                ],
                None,
                None,
            )
            .await,
            Ok(0)
        );
        let sent = ui.take();
        let seen: Vec<&str> = sent.iter().map(|(op, _)| op.as_str()).collect();
        assert_eq!(
            seen,
            [ops::IDENTIFY, ops::PROJECT_ENSURE, ops::TAB_OPEN],
            "{sent:?}"
        );
        assert_eq!(sent[1].1["name"], "proj");
        assert_eq!(
            sent[2].1["project_id"], "42",
            "must use the ensured project's id"
        );

        assert_eq!(
            run_argv_env(
                &[
                    "--socket",
                    &ui.socket,
                    "open",
                    "--project",
                    "proj",
                    "--cwd",
                    "/ensured/cwd",
                    "--focus",
                ],
                None,
                None,
            )
            .await,
            Ok(0)
        );
        let sent = ui.take();
        let seen: Vec<&str> = sent.iter().map(|(op, _)| op.as_str()).collect();
        assert_eq!(
            seen,
            [
                ops::IDENTIFY,
                ops::PROJECT_ENSURE,
                ops::TAB_OPEN,
                ops::TAB_FOCUS
            ],
            "{sent:?}"
        );
        assert_eq!(sent[3].1["tab_id"], "99", "focuses the newly opened tab");
    }

    // ------------------------------------------------------------------
    // Plan 072 D12 / #536: `tab open --cwd-from-tab` and `--here`
    // ------------------------------------------------------------------

    /// `--cwd-from-tab <id>` sends the id as the wire's string-wrapped
    /// `cwd_from_tab`; without the flag the key is absent, not `null`.
    #[tokio::test]
    async fn cwd_from_tab_flag_sends_the_id_and_is_absent_without_it() {
        let ui = FakeUi::start("cwd-from-tab-flag", answer_ensure_and_open);
        assert_eq!(
            run_argv(
                &[
                    "--socket",
                    &ui.socket,
                    "tab",
                    "open",
                    "--project-id",
                    "1",
                    "--cwd-from-tab",
                    "7",
                ],
                None,
            )
            .await,
            Ok(0)
        );
        let sent = ui.take();
        assert_eq!(sent[0].0, ops::TAB_OPEN, "{sent:?}");
        assert_eq!(sent[0].1["cwd_from_tab"], "7", "{sent:?}");

        assert_eq!(
            run_argv(
                &["--socket", &ui.socket, "tab", "open", "--project-id", "1"],
                None,
            )
            .await,
            Ok(0)
        );
        let sent = ui.take();
        assert!(
            sent[0].1.get("cwd_from_tab").is_none(),
            "no flag ⇒ the key is absent: {:?}",
            sent[0].1
        );
    }

    /// `--cwd-from-tab` is a [`LocalTab`]: a host ref is refused by name,
    /// same as every other local-only `--tab`.
    #[test]
    fn cwd_from_tab_refuses_a_host_ref() {
        let error = parse(&["tab", "open", "--project-id", "1", "--cwd-from-tab", "h1.7"])
            .expect_err("a host ref is refused");
        let refused = CliError::from_clap(&error);
        assert_eq!((refused.exit_code(), refused.code()), (2, "usage"));
        assert!(
            refused
                .message()
                .starts_with(&format!("{}\n", host_refusal("tab open", "h1.7"))),
            "{}",
            refused.message()
        );
    }

    /// `--here` sends `$ROOST_TAB_ID` as `cwd_from_tab` when the target is
    /// this call's inherited `ROOST_SOCKET` — a local session tab
    /// included, which still reaches the window that owns it (D3).
    #[tokio::test]
    async fn here_sends_the_inherited_socket_tab_id() {
        let ui = FakeUi::start("here-ok", answer_ensure_and_open);
        let environment = tab_env_of(&ui.socket, "/not/the/session", &[]);
        let args = parse(&["tab", "open", "--project-id", "1", "--here"]).expect("parses");
        assert_eq!(run(args, Some("9"), None, &environment).await, Ok(0));
        let sent = ui.take();
        assert_eq!(sent[0].0, ops::TAB_OPEN, "{sent:?}");
        assert_eq!(sent[0].1["cwd_from_tab"], "9", "{sent:?}");
    }

    /// `--here` is `usage`, exit 2, before anything is dialled, whenever
    /// `$ROOST_TAB_ID` would not name a tab in this call's own address
    /// space: no `ROOST_SOCKET` origin at all, or an explicit `--socket`
    /// or `--target` naming the target instead (`ROOST_SOCKET` still wins
    /// the ladder against a bare `--target`, so "explicit" has to be
    /// checked separately from the winning origin — see
    /// [`window::inherited`]).
    #[tokio::test]
    async fn here_without_the_inherited_socket_is_a_usage_error() {
        let error = run(
            parse(&["tab", "open", "--project-id", "1", "--here"]).expect("parses"),
            Some("9"),
            None,
            &Environment::default(),
        )
        .await
        .expect_err("no ROOST_SOCKET origin at all");
        assert_eq!((error.exit_code(), error.code()), (2, "usage"), "{error:?}");

        let ui = FakeUi::start("here-explicit-socket", answer_ensure_and_open);
        let environment = tab_env_of(&ui.socket, "/not/the/session", &[]);
        let error = run(
            parse(&[
                "--socket",
                &ui.socket,
                "tab",
                "open",
                "--project-id",
                "1",
                "--here",
            ])
            .expect("parses"),
            Some("9"),
            None,
            &environment,
        )
        .await
        .expect_err("--socket names the target explicitly");
        assert_eq!((error.exit_code(), error.code()), (2, "usage"), "{error:?}");
        assert!(ui.take().is_empty(), "refused before dialling");

        let error = run(
            parse(&[
                "--target",
                "iced",
                "tab",
                "open",
                "--project-id",
                "1",
                "--here",
            ])
            .expect("parses"),
            Some("9"),
            None,
            &environment,
        )
        .await
        .expect_err(
            "--target names the target explicitly, though ROOST_SOCKET still wins the ladder",
        );
        assert_eq!((error.exit_code(), error.code()), (2, "usage"), "{error:?}");
        assert!(ui.take().is_empty(), "refused before dialling");
    }

    /// #503: `--no-activate` is refused beside `--focus` before anything
    /// is dialled, on both verbs that open a tab.
    #[test]
    fn no_activate_beside_focus_is_a_usage_error() {
        for argv in [
            &[
                "roostctl",
                "open",
                "--project",
                "x",
                "--focus",
                "--no-activate",
            ][..],
            &[
                "roostctl",
                "tab",
                "open",
                "--project-id",
                "1",
                "--no-activate",
                "--focus",
            ],
        ] {
            let argv: Vec<OsString> = argv.iter().map(OsString::from).collect();
            let error = Args::try_parse_from(&argv).expect_err("the flags conflict");
            assert_eq!(
                error.kind(),
                clap::error::ErrorKind::ArgumentConflict,
                "{argv:?}"
            );
            assert_eq!(refuse_command_line(&error, &argv), 2, "{argv:?}");
        }
    }

    /// #503: `--no-activate` is `activate: false` on the `tab.open` both
    /// verbs send, and without it the key is not sent at all. A server
    /// that refuses the field is the answer, verbatim: no second
    /// `tab.open` without it.
    #[tokio::test]
    async fn no_activate_sends_activate_false_and_nothing_otherwise() {
        let ui = FakeUi::start("no-activate", answer_ensure_and_open);
        let open = ["open", "--project", "proj", "--cwd", "/x"];
        let tab_open = ["tab", "open", "--project-id", "42"];
        for verb in [&open[..], &tab_open[..]] {
            for no_activate in [false, true] {
                let mut argv = vec!["--socket", ui.socket.as_str()];
                argv.extend_from_slice(verb);
                if no_activate {
                    argv.push("--no-activate");
                }
                assert_eq!(run_argv(&argv, None).await, Ok(0), "{argv:?}");
                let sent = ui.take();
                let opens: Vec<_> = sent.iter().filter(|(op, _)| op == ops::TAB_OPEN).collect();
                assert_eq!(opens.len(), 1, "{argv:?}: {sent:?}");
                let activate = opens[0].1.get("activate");
                if no_activate {
                    assert_eq!(activate, Some(&serde_json::json!(false)), "{argv:?}");
                } else {
                    assert_eq!(activate, None, "{argv:?}");
                }
                assert!(
                    sent.iter().all(|(op, _)| op != ops::TAB_FOCUS),
                    "{argv:?}: {sent:?}"
                );
            }
        }

        let refusing = FakeUi::start("no-activate-refused", |op| match op {
            "tab.open" => Err((
                "unknown-field",
                "unknown field `activate`, expected one of `project_id`, `env`, `origin`",
            )),
            _ => answer_ensure_and_open(op),
        });
        let error = run_argv(
            &[
                "--socket",
                &refusing.socket,
                "tab",
                "open",
                "--project-id",
                "42",
                "--no-activate",
            ],
            None,
        )
        .await
        .expect_err("the server refuses the field");
        assert_eq!(
            error,
            CliError::Server {
                code: "unknown-field".into(),
                message: "unknown field `activate`, expected one of `project_id`, `env`, `origin`"
                    .into(),
            }
        );
        let sent = refusing.take();
        assert_eq!(
            sent.iter().filter(|(op, _)| op == ops::TAB_OPEN).count(),
            1,
            "{sent:?}"
        );
    }

    fn desk_opener() -> opener::Opener {
        opener::Opener::Local(
            [("DISPLAY", ":4"), ("SSH_AUTH_SOCK", "/desk/agent")]
                .map(|(name, value)| (name.to_string(), value.to_string()))
                .into(),
        )
    }

    fn laptop_opener() -> opener::Opener {
        opener::Opener::Remote(roost_ipc::messages::TabOrigin {
            ssh_connection: Some("10.0.0.2 5 10.0.0.1 22".into()),
            ssh_client: Some("10.0.0.2 5 22".into()),
        })
    }

    /// The `env` and `origin` a recorded `tab.open` carried.
    fn stated(
        params: &serde_json::Value,
    ) -> (Option<serde_json::Value>, Option<serde_json::Value>) {
        (params.get("env").cloned(), params.get("origin").cloned())
    }

    fn tab_opens(sent: &[(String, serde_json::Value)]) -> Vec<&serde_json::Value> {
        sent.iter()
            .filter(|(op, _)| op == ops::TAB_OPEN)
            .map(|(_, params)| params)
            .collect()
    }

    /// Plan 085 D7: both verbs that open a tab state this roostctl as its
    /// opener — `env` at the machine, `origin` in an SSH login — on the
    /// socket the ladder resolved, whatever kind of UI that is.
    #[tokio::test]
    async fn tab_open_and_open_state_roostctl_as_the_tabs_opener() {
        let ui = FakeUi::start("opener-stated", answer_ensure_and_open);
        let desk = serde_json::json!({ "DISPLAY": ":4", "SSH_AUTH_SOCK": "/desk/agent" });
        let laptop = serde_json::json!({
            "ssh_connection": "10.0.0.2 5 10.0.0.1 22",
            "ssh_client": "10.0.0.2 5 22",
        });
        for verb in [
            &["open", "--project", "proj", "--cwd", "/x"][..],
            &["tab", "open", "--project-id", "42"],
        ] {
            for (opener, expected) in [
                (desk_opener(), (Some(desk.clone()), None)),
                (laptop_opener(), (None, Some(laptop.clone()))),
            ] {
                let environment = Environment {
                    opener,
                    ..Environment::default()
                };
                let mut argv = vec!["--socket", ui.socket.as_str()];
                argv.extend_from_slice(verb);
                let args = parse(&argv).unwrap();
                assert_eq!(run(args, None, None, &environment).await, Ok(0), "{argv:?}");
                let sent = ui.take();
                let opens = tab_opens(&sent);
                assert_eq!(opens.len(), 1, "{argv:?}: {sent:?}");
                assert_eq!(stated(opens[0]), expected, "{argv:?}");
            }
        }
    }

    /// `open_tab` on a connection already dialled to `ui`.
    async fn open_tab_on(ui: &FakeUi, opener: opener::Opener) -> Result<TabOpenResult, CliError> {
        let selector = TargetSelector::default();
        let environment = Environment {
            opener,
            ..Environment::default()
        };
        let mut socket = UiSocket::new(&selector, &environment, false);
        socket.client = Some(dial(Path::new(&ui.socket)).await.unwrap());
        open_tab(
            &mut socket,
            TabOpenParams {
                project_id: 42,
                ..TabOpenParams::default()
            },
        )
        .await
    }

    /// Sets one process-global variable for the life of the guard. Hold
    /// [`TEST_ENV`] across it.
    struct EnvVar {
        key: &'static str,
        prev: Option<std::ffi::OsString>,
    }

    impl EnvVar {
        fn set(key: &'static str, value: impl AsRef<std::ffi::OsStr>) -> Self {
            let prev = std::env::var_os(key);
            std::env::set_var(key, value);
            EnvVar { key, prev }
        }
    }

    impl Drop for EnvVar {
        fn drop(&mut self) {
            match self.prev.take() {
                Some(value) => std::env::set_var(self.key, value),
                None => std::env::remove_var(self.key),
            }
        }
    }

    /// Plan 089 D2: `--target mac` names the iced `Roost.app`, so the
    /// ladder's `Mac` answer is told its opener like any other target, on
    /// every OS — `env` at the machine and `origin` over SSH.
    #[tokio::test]
    async fn tab_open_states_its_opener_to_a_mac_profile_target() {
        let _env = TEST_ENV.lock().await;
        let root = short_socket_dir("opener-mac");
        let _paths = if cfg!(target_os = "macos") {
            EnvVar::set("HOME", &root)
        } else {
            EnvVar::set("XDG_RUNTIME_DIR", &root)
        };
        let socket = roost_ipc::paths::BundleProfile::mac()
            .expect("mac profile")
            .socket_path;
        assert!(
            socket.starts_with(&root),
            "{socket:?} is not under {root:?}"
        );
        std::fs::create_dir_all(socket.parent().expect("a socket dir")).unwrap();
        let ui = FakeUi::start_at(&socket, answer_ensure_and_open);
        let desk = serde_json::json!({ "DISPLAY": ":4", "SSH_AUTH_SOCK": "/desk/agent" });
        let laptop = serde_json::json!({
            "ssh_connection": "10.0.0.2 5 10.0.0.1 22",
            "ssh_client": "10.0.0.2 5 22",
        });
        for (opener, expected) in [
            (desk_opener(), (Some(desk), None)),
            (laptop_opener(), (None, Some(laptop))),
        ] {
            let environment = Environment {
                opener,
                ..Environment::default()
            };
            let argv = ["--target", "mac", "tab", "open", "--project-id", "42"];
            let args = parse(&argv).unwrap();
            assert_eq!(run(args, None, None, &environment).await, Ok(0));
            let sent = ui.take();
            let opens = tab_opens(&sent);
            assert_eq!(opens.len(), 1, "{sent:?}");
            assert_eq!(stated(opens[0]), expected);
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A stand-in UI that refuses the first `tab.open` it is sent with
    /// `refusal` and answers everything else as [`answer_ensure_and_open`].
    fn refusing_first_open(tag: &str, refusal: (&'static str, &'static str)) -> FakeUi {
        let opens = std::sync::atomic::AtomicUsize::new(0);
        FakeUi::start(tag, move |op| {
            if op == ops::TAB_OPEN && opens.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                return Err(refusal);
            }
            answer_ensure_and_open(op)
        })
    }

    /// Plan 085 D7: a server that refuses `env` or `origin` by name — a
    /// protocol-6 session — is asked once more with neither.
    #[tokio::test]
    async fn a_server_refusing_the_opener_by_name_is_asked_again_without_it() {
        for (tag, refusal, opener) in [
            (
                "opener-serde-env",
                "unknown field `env`, expected one of `project_id`, `cwd`, `origin`",
                desk_opener(),
            ),
            (
                "opener-serde-origin",
                "unknown field `origin`, expected one of `project_id`, `env`",
                laptop_opener(),
            ),
        ] {
            let ui = refusing_first_open(tag, ("unknown-field", refusal));
            let opened = open_tab_on(&ui, opener).await;
            assert!(opened.is_ok(), "{refusal}: {opened:?}");
            let sent = ui.take();
            let opens = tab_opens(&sent);
            assert_eq!(opens.len(), 2, "exactly one retry for {refusal}: {sent:?}");
            assert_ne!(stated(opens[0]), (None, None), "{refusal}");
            assert_eq!(
                stated(opens[1]),
                (None, None),
                "the retry drops both: {refusal}"
            );
            assert_eq!(opens[1]["project_id"], "42", "{refusal}");
        }
    }

    /// Any other `unknown-field` is the answer, unretried: a key inside
    /// `origin`, and another field whose serde refusal goes on to list
    /// every field `tab.open` knows, `env` and `origin` among them. (A
    /// refused `activate` is pinned the same way by
    /// [`no_activate_sends_activate_false_and_nothing_otherwise`].)
    #[tokio::test]
    async fn any_other_unknown_field_surfaces_unretried() {
        for (tag, refusal) in [
            (
                "opener-inner-key",
                "unknown field `ssh_tty`, expected `ssh_connection` or `ssh_client`",
            ),
            (
                "opener-other-field",
                "unknown field `actvate`, expected one of `project_id`, `cwd`, `argv`, \
                 `cols`, `rows`, `title`, `activate`, `cwd_from_tab`, `env`, `origin`",
            ),
        ] {
            let ui = refusing_first_open(tag, ("unknown-field", refusal));
            let error = open_tab_on(&ui, laptop_opener())
                .await
                .expect_err("the refusal surfaces");
            assert_eq!(
                error,
                CliError::Server {
                    code: "unknown-field".into(),
                    message: refusal.into(),
                }
            );
            assert_eq!(tab_opens(&ui.take()).len(), 1, "{refusal}");
        }
    }

    #[tokio::test]
    async fn open_hold_rewrites_argv_like_tab_open_does() {
        let _env = TEST_ENV.lock().await;
        let ui = FakeUi::start("open-hold", answer_ensure_and_open);
        assert_eq!(
            run_argv_env(
                &[
                    "--socket",
                    &ui.socket,
                    "open",
                    "--project",
                    "proj",
                    "--cwd",
                    "/x",
                    "--hold",
                    "--",
                    "make",
                    "test",
                ],
                None,
                None,
            )
            .await,
            Ok(0)
        );
        let sent = ui.take();
        let opened = sent
            .iter()
            .find(|(op, _)| op == ops::TAB_OPEN)
            .expect("tab.open sent");
        let argv: Vec<String> = serde_json::from_value(opened.1["argv"].clone()).unwrap();
        assert_eq!(
            argv,
            launch_argv(
                vec!["make".to_string(), "test".to_string()],
                true,
                false,
                std::env::var_os("SHELL").as_deref(),
                cfg!(target_os = "macos"),
            )
            .unwrap()
            .argv
        );
    }

    #[tokio::test]
    async fn open_refuses_busy_during_a_backend_switch_before_project_ensure() {
        let ui = FakeUi::start("switch-in-progress", |op| match op {
            "identify" => Ok(fake_identify_mid_switch()),
            _ => Err(("unknown-op", "not faked")),
        });
        let error = run_argv(
            &[
                "--socket",
                &ui.socket,
                "open",
                "--project",
                "x",
                "--cwd",
                "/x",
            ],
            None,
        )
        .await
        .expect_err("a switch is in progress");
        assert_eq!(
            error,
            CliError::Server {
                code: roost_ipc::codes::BUSY.into(),
                message: roost_ipc::local_route::SWITCH_BUSY_MESSAGE.into(),
            }
        );
        assert_eq!(error.exit_code(), 1);
        let sent = ui.take();
        assert_eq!(
            sent.iter().map(|(op, _)| op.as_str()).collect::<Vec<_>>(),
            vec![ops::IDENTIFY],
            "{sent:?}"
        );
    }

    #[tokio::test]
    async fn open_passes_through_a_not_found_from_tab_open_verbatim() {
        let ui = FakeUi::start("open-not-found", |op| match op {
            "identify" => Ok(fake_identify(0)),
            "project.ensure" => Ok(fake_project_ensure_result()),
            "tab.open" => Err(("not-found", "project 42 is gone")),
            _ => Err(("unknown-op", "not faked")),
        });
        let error = run_argv(
            &[
                "--socket",
                &ui.socket,
                "open",
                "--project",
                "x",
                "--cwd",
                "/x",
            ],
            None,
        )
        .await
        .expect_err("the project vanished between the two calls");
        assert_eq!(
            error,
            CliError::Server {
                code: "not-found".into(),
                message: "project 42 is gone".into(),
            }
        );
    }

    // ------------------------------------------------------------------
    // `rpc`
    // ------------------------------------------------------------------

    #[test]
    fn rpc_argv_parses_with_and_without_params() {
        let bare = parse(&["rpc", "tab.list"]).expect("no params");
        match bare.command {
            Cmd::Rpc { op, params } => {
                assert_eq!(op, "tab.list");
                assert_eq!(params, None);
            }
            other => panic!("{other:?}"),
        }

        let with_params =
            parse(&["rpc", "tab.write", r#"{"tab_id":"4"}"#]).expect("params argument");
        match with_params.command {
            Cmd::Rpc { op, params } => {
                assert_eq!(op, "tab.write");
                assert_eq!(params.as_deref(), Some(r#"{"tab_id":"4"}"#));
            }
            other => panic!("{other:?}"),
        }

        let from_stdin = parse(&["rpc", "tab.write", "-"]).expect("dash for stdin");
        assert!(
            matches!(&from_stdin.command, Cmd::Rpc { params: Some(p), .. } if p == "-"),
            "{:?}",
            from_stdin.command
        );

        for spelled in [
            vec!["--json", "rpc", "tab.list"],
            vec!["rpc", "tab.list", "--json"],
        ] {
            let args = parse(&spelled).unwrap_or_else(|e| panic!("{spelled:?}: {e}"));
            assert!(args.json, "{spelled:?}");
            assert!(matches!(args.command, Cmd::Rpc { .. }), "{spelled:?}");
        }
    }

    /// Params that don't parse as JSON, or that parse as something other
    /// than an object, are refused before the socket is dialled — the
    /// same "checked before it's dialled" posture [`require_tab`] takes,
    /// proven the same way: nothing is listening at `socket`, so a verb
    /// that dialled first would fail `connection`, never `usage`.
    #[tokio::test]
    async fn rpc_params_must_be_a_json_object() {
        let socket = nowhere("rpc-bad-params");
        for bad in ["[1,2,3]", "\"a string\"", "42", "not json", ""] {
            let refused = run_argv(&["--socket", &socket, "rpc", "tab.list", bad], None)
                .await
                .expect_err(bad);
            assert!(matches!(refused, CliError::Usage(_)), "{bad}: {refused:?}");
            assert_eq!(refused.exit_code(), 2, "{bad}");
        }
    }

    #[tokio::test]
    async fn rpc_sends_the_op_verbatim_with_params_or_an_empty_object() {
        let ui = FakeUi::start("rpc-ok", |_| Ok(serde_json::json!({"ok": true})));

        assert_eq!(
            run_argv(&["--socket", &ui.socket, "rpc", "tab.list"], None).await,
            Ok(0)
        );
        assert_eq!(
            ui.take(),
            vec![("tab.list".to_string(), serde_json::json!({}))]
        );

        assert_eq!(
            run_argv(
                &[
                    "--socket",
                    &ui.socket,
                    "rpc",
                    "tab.write",
                    r#"{"tab_id":"4"}"#,
                ],
                None,
            )
            .await,
            Ok(0)
        );
        assert_eq!(
            ui.take(),
            vec![("tab.write".to_string(), serde_json::json!({"tab_id": "4"}))]
        );
    }

    /// The server's own `unknown-op` reaches the caller verbatim — `rpc`
    /// validates nothing about the op name itself.
    #[tokio::test]
    async fn rpc_passes_an_unknown_op_through_to_the_servers_refusal() {
        let ui = FakeUi::start("rpc-unknown-op", |_| {
            Err(("unknown-op", "no such op: no.such.op"))
        });
        let error = run_argv(&["--socket", &ui.socket, "rpc", "no.such.op"], None)
            .await
            .expect_err("the server refused");
        assert_eq!(
            error,
            CliError::Server {
                code: "unknown-op".into(),
                message: "no such op: no.such.op".into(),
            }
        );
        assert_eq!(error.exit_code(), 1);
    }

    /// `require_tab`'s call sites are the policy; the const is what a
    /// reader (and the skill) sees of it. Read off this file's own source
    /// so a handler cannot refuse without being listed, nor be listed
    /// without refusing.
    #[test]
    fn the_mutating_list_names_exactly_the_verbs_that_call_require_tab() {
        let source = include_str!("main.rs");
        let needle = concat!("require", "_tab(");
        let mut called: Vec<&str> = source
            .match_indices(needle)
            .filter_map(|(at, _)| {
                let rest = source[at + needle.len()..].trim_start().strip_prefix('"')?;
                Some(&rest[..rest.find('"')?])
            })
            .collect();
        called.sort_unstable();
        let mut listed = MUTATING_TAB_VERBS.to_vec();
        listed.sort_unstable();
        assert_eq!(called, listed);
    }

    /// A new verb that takes `--tab` has to be put on one side or the
    /// other, so it cannot pick up the active-tab fallback by omission.
    #[test]
    fn every_verb_that_takes_a_tab_is_mutating_or_a_known_reader() {
        const READERS: &[&str] = &[
            "wait",
            "events",
            "tab dump",
            "tab memory",
            "tab send-file",
            "doctor",
        ];
        let mut with_tab: Vec<String> = leaf_verbs()
            .into_iter()
            .filter(|(_, cmd)| cmd.get_arguments().any(|arg| arg.get_id() == "tab"))
            .map(|(name, _)| name)
            .collect();
        with_tab.sort();
        let mut classified: Vec<String> = MUTATING_TAB_VERBS
            .iter()
            .chain(READERS)
            .map(|verb| verb.to_string())
            .collect();
        classified.sort();
        assert_eq!(with_tab, classified);
    }

    // `roostctl skill` and the skill files it embeds (plan 066 §3.3).

    /// The executable fence marker; a harness replays exactly these.
    const RECIPE_FENCE: &str = "```bash roost-recipe";

    /// `SKILL.md`, the file every rule below reads.
    fn skill_md() -> &'static str {
        roost_agent_install::skill_files::skill_md()
    }

    /// Every Markdown file of the skill, by its path under `skills/roost/`.
    fn skill_markdown() -> impl Iterator<Item = (&'static str, &'static str)> {
        roost_agent_install::skill_files::SKILL_FILES
            .iter()
            .copied()
            .filter(|(path, _)| path.ends_with(".md"))
    }

    /// Each ` ```bash roost-recipe ` fence as its logical lines — a
    /// trailing `\` joins the next line — with the line number in `file`
    /// each starts on.
    fn recipe_fences(file: &str, doc: &str) -> Vec<Vec<(usize, String)>> {
        let mut fences = Vec::new();
        let mut open: Option<Vec<(usize, String)>> = None;
        let mut continued: Option<(usize, String)> = None;
        for (index, line) in doc.lines().enumerate() {
            let number = index + 1;
            let Some(fence) = open.as_mut() else {
                if line.trim_end() == RECIPE_FENCE {
                    open = Some(Vec::new());
                } else {
                    assert!(
                        !(line.starts_with("```") && line.contains("roost-recipe")),
                        "{file}:{number}: a misspelt recipe fence would be skipped: {line}"
                    );
                }
                continue;
            };
            if line.trim_end() == "```" {
                assert!(continued.is_none(), "{file}:{number}: a fence ends on `\\`");
                if let Some(fence) = open.take() {
                    fences.push(fence);
                }
                continue;
            }
            let (start, mut text) = continued.take().unwrap_or((number, String::new()));
            match line.strip_suffix('\\') {
                Some(head) => {
                    text.push_str(head);
                    continued = Some((start, text));
                }
                None => {
                    text.push_str(line);
                    fence.push((start, text));
                }
            }
        }
        assert!(open.is_none(), "{file} ends inside a recipe fence");
        fences
    }

    #[derive(Debug, PartialEq)]
    enum ShellToken {
        Word(String),
        /// `|`, `;`, `&`, `$(`, `)`, a redirection: whatever ends a command.
        Operator,
    }

    /// `"$PWD"` → `/tmp`; any other variable (`$tab`, `$ROOST_TAB_ID`) → a
    /// tab id, which is also a valid string for every other flag.
    fn expand_variable(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) -> String {
        let braced = chars.next_if_eq(&'{').is_some();
        let mut name = String::new();
        while let Some(c) = chars.next_if(|c| c.is_ascii_alphanumeric() || *c == '_') {
            name.push(c);
        }
        if braced {
            assert_eq!(
                chars.next(),
                Some('}'),
                "only a plain ${{name}} is expanded"
            );
        }
        if name.is_empty() {
            return "$".into();
        }
        if name == "PWD" {
            "/tmp".into()
        } else {
            "7".into()
        }
    }

    /// Split one recipe line the way `sh` would, as far as recovering each
    /// `roostctl` argv needs: quotes, escapes, variables, comments, and the
    /// operators that end a command. A construct it does not model panics
    /// rather than being skipped.
    fn shell_tokens(line: &str) -> Vec<ShellToken> {
        let mut tokens = Vec::new();
        let mut word: Option<String> = None;
        let mut chars = line.chars().peekable();
        fn end(word: &mut Option<String>, tokens: &mut Vec<ShellToken>) {
            tokens.extend(word.take().map(ShellToken::Word));
        }
        while let Some(c) = chars.next() {
            match c {
                c if c.is_whitespace() => end(&mut word, &mut tokens),
                '#' if word.is_none() => break,
                '\'' => {
                    let text = word.get_or_insert_with(String::new);
                    loop {
                        match chars.next().expect("an unclosed single quote") {
                            '\'' => break,
                            c => text.push(c),
                        }
                    }
                }
                '"' => {
                    let text = word.get_or_insert_with(String::new);
                    loop {
                        match chars.next().expect("an unclosed double quote") {
                            '"' => break,
                            '\\' => {
                                let next = chars.next().expect("a trailing backslash");
                                if !matches!(next, '"' | '\\' | '$' | '`') {
                                    text.push('\\');
                                }
                                text.push(next);
                            }
                            '$' => {
                                assert!(
                                    chars.peek() != Some(&'('),
                                    "unparsed: $( inside quotes in `{line}`"
                                );
                                text.push_str(&expand_variable(&mut chars));
                            }
                            '`' => panic!("unparsed: a backtick in `{line}`"),
                            c => text.push(c),
                        }
                    }
                }
                '\\' => {
                    let next = chars.next().expect("a trailing backslash");
                    word.get_or_insert_with(String::new).push(next);
                }
                '$' if chars.peek() == Some(&'(') => {
                    chars.next();
                    end(&mut word, &mut tokens);
                    tokens.push(ShellToken::Operator);
                }
                '$' => {
                    let value = expand_variable(&mut chars);
                    word.get_or_insert_with(String::new).push_str(&value);
                }
                '`' => panic!("unparsed: a backtick in `{line}`"),
                '|' | ';' | '&' | '(' | ')' | '<' | '>' => {
                    end(&mut word, &mut tokens);
                    tokens.push(ShellToken::Operator);
                }
                c => word.get_or_insert_with(String::new).push(c),
            }
        }
        end(&mut word, &mut tokens);
        tokens
    }

    /// Every `roostctl` a recipe line runs, as the argv after the program
    /// name, with the placeholders `N` and `X` given real values.
    fn roostctl_argvs(line: &str) -> Vec<Vec<String>> {
        let tokens = shell_tokens(line);
        tokens
            .iter()
            .enumerate()
            .filter(|(_, token)| **token == ShellToken::Word("roostctl".into()))
            .map(|(at, _)| {
                tokens[at + 1..]
                    .iter()
                    .map_while(|token| match token {
                        ShellToken::Word(word) => Some(match word.as_str() {
                            "N" => "7".to_string(),
                            "X" => "review".to_string(),
                            _ => word.clone(),
                        }),
                        ShellToken::Operator => None,
                    })
                    .collect()
            })
            .collect()
    }

    /// The splitter is what the parity test trusts, so it is pinned on the
    /// shapes the recipes use.
    #[test]
    fn the_recipe_splitter_recovers_each_roostctl_argv() {
        let strings = |words: &[&str]| words.iter().map(|w| w.to_string()).collect::<Vec<_>>();
        assert_eq!(
            roostctl_argvs(
                r#"tab=$(roostctl open --project X --cwd "$PWD" --json -- sh -c 'a; echo "b $?"' | jq -r .tab.id)"#
            ),
            vec![strings(&[
                "open",
                "--project",
                "review",
                "--cwd",
                "/tmp",
                "--json",
                "--",
                "sh",
                "-c",
                r#"a; echo "b $?""#,
            ])]
        );
        assert_eq!(
            roostctl_argvs("timeout 30 roostctl events --tab N | jq -c . # watch"),
            vec![strings(&["events", "--tab", "7"])]
        );
        assert_eq!(
            roostctl_argvs(
                r#"roostctl wait --tab "$tab" --text 'a b'; roostctl tab dump --tab ${tab}"#
            ),
            vec![
                strings(&["wait", "--tab", "7", "--text", "a b"]),
                strings(&["tab", "dump", "--tab", "7"]),
            ]
        );
        assert_eq!(
            roostctl_argvs(
                r#"roostctl tab send --tab N --bytes 'echo "x "y $?\n' && roostctl identify"#
            ),
            vec![
                strings(&["tab", "send", "--tab", "7", "--bytes", r#"echo "x "y $?\n"#]),
                strings(&["identify"]),
            ]
        );
        assert!(roostctl_argvs("# roostctl identify").is_empty());
    }

    /// What makes a recipe line that clap accepts wrong to teach: the
    /// `skill` group parses a bare call and any subcommand word, and
    /// `wait` refuses combinations clap lets through.
    fn recipe_refusal(args: &Args) -> Option<String> {
        match &args.command {
            Cmd::Skill { cmd: None } => {
                Some("bare `skill` prints help; `skill show` prints the skill".into())
            }
            Cmd::Skill {
                cmd: Some(SkillCmd::Unknown(_)),
            } => Some("not a `skill` subcommand".into()),
            Cmd::Wait(wait) => wait::check(wait)
                .err()
                .map(|refused| refused.message().to_string()),
            _ => None,
        }
    }

    #[test]
    fn a_recipe_with_bare_or_unknown_skill_is_refused() {
        for argv in [&["skill"][..], &["skill", "shwo"]] {
            let args = parse(argv).unwrap_or_else(|e| panic!("{argv:?}: {e}"));
            assert!(recipe_refusal(&args).is_some(), "{argv:?}");
        }
        for argv in [&["skill", "show"][..], &["skill", "install"], &["identify"]] {
            let args = parse(argv).unwrap_or_else(|e| panic!("{argv:?}: {e}"));
            assert_eq!(recipe_refusal(&args), None, "{argv:?}");
        }
    }

    #[test]
    fn a_recipe_with_a_wait_run_would_refuse_is_refused() {
        for argv in [
            &["wait", "--tab", "7", "--gone", "--text", "x"][..],
            &["wait", "--tab", "7,8", "--text", "x"],
            &["wait", "--tab", "7,,8", "--state", "idle"],
            &["wait", "--tab", "7"],
        ] {
            let args = parse(argv).unwrap_or_else(|e| panic!("{argv:?}: {e}"));
            assert!(recipe_refusal(&args).is_some(), "{argv:?}");
        }
        for argv in [
            &[
                "wait",
                "--tab",
                "7,8",
                "--state",
                "idle",
                "--state",
                "needs_input",
                "--gone",
            ][..],
            &["wait", "--tab", "7", "--text", "x"],
        ] {
            let args = parse(argv).unwrap_or_else(|e| panic!("{argv:?}: {e}"));
            assert_eq!(recipe_refusal(&args), None, "{argv:?}");
        }
    }

    /// Every `roostctl` in every executable fence of every skill file
    /// parses through clap, so a recipe pins its options and not only its
    /// verb names.
    #[test]
    fn every_skill_recipe_parses_as_a_roostctl_command_line() {
        assert!(
            !recipe_fences("SKILL.md", skill_md()).is_empty(),
            "SKILL.md has no `{RECIPE_FENCE}` fence"
        );
        for (file, doc) in skill_markdown() {
            for fence in &recipe_fences(file, doc) {
                let mut invocations = 0;
                for (number, line) in fence {
                    let argvs = roostctl_argvs(line);
                    if line.contains("roostctl") {
                        assert!(
                            !argvs.is_empty(),
                            "{file}:{number}: `{line}` names roostctl but runs none"
                        );
                    }
                    for argv in argvs {
                        invocations += 1;
                        let full =
                            std::iter::once("roostctl".to_string()).chain(argv.iter().cloned());
                        match Args::try_parse_from(full) {
                            Err(error) => panic!(
                                "{file}:{number}: `{line}` does not parse as {argv:?}:\n{error}"
                            ),
                            Ok(args) => {
                                if let Some(why) = recipe_refusal(&args) {
                                    panic!("{file}:{number}: `{line}`: {why}");
                                }
                            }
                        }
                    }
                }
                let first = fence.first().map_or(0, |(number, _)| *number);
                assert!(
                    invocations > 0,
                    "the recipe fence at {file}:{first} runs no roostctl"
                );
            }
        }
    }

    /// The skill's rule about `--tab` is the agent-facing copy of
    /// [`MUTATING_TAB_VERBS`], so a verb added there must be named here.
    #[test]
    fn the_skill_tab_rule_names_every_mutating_verb() {
        let (_, rules) = skill_md()
            .split_once("\n## Rules\n")
            .expect("a Rules section");
        let rules = rules.split("\n## ").next().unwrap_or(rules);
        let mut items: Vec<String> = Vec::new();
        let mut in_item = false;
        for line in rules.lines() {
            if let Some(start) = line.strip_prefix("- ") {
                items.push(start.to_string());
                in_item = true;
            } else if line.trim().is_empty() || line.starts_with('|') {
                in_item = false;
            } else if in_item {
                let item = items.last_mut().expect("a continued item");
                item.push(' ');
                item.push_str(line.trim());
            }
        }
        let items: Vec<String> = items
            .iter()
            .map(|item| item.split_whitespace().collect::<Vec<_>>().join(" "))
            .collect();
        let rule = items
            .iter()
            .find(|item| item.contains("`--tab`"))
            .expect("a Rules item about `--tab`");
        assert!(rule.starts_with("Always pass `--tab`"), "{rule}");
        for verb in MUTATING_TAB_VERBS {
            assert!(
                rule.contains(&format!("`{verb}`")),
                "the --tab rule does not name `{verb}`: {rule}"
            );
        }
    }

    /// AC3: what `skill show` prints is the file the plugin installs, read
    /// from disk rather than through the same `include_str!`.
    #[test]
    fn skill_show_prints_skill_md_byte_for_byte() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../skills/roost/SKILL.md");
        let on_disk = std::fs::read_to_string(&path).expect("skills/roost/SKILL.md");
        let (topic, content) = skill_document(None).expect("SKILL.md");

        let mut printed = Vec::new();
        assert_eq!(write_skill(&mut printed, false, topic, content), Ok(0));
        assert!(
            printed == on_disk.as_bytes(),
            "`roostctl skill show` printed {} bytes, SKILL.md has {}",
            printed.len(),
            on_disk.len()
        );

        let mut printed = Vec::new();
        assert_eq!(write_skill(&mut printed, true, topic, content), Ok(0));
        let envelope: serde_json::Value =
            serde_json::from_slice(&printed).expect("one JSON document");
        assert_eq!(
            envelope,
            serde_json::json!({"topic": "roost", "format": "markdown", "content": on_disk})
        );
    }

    /// Every reference file is reachable by its stem, and a name that is
    /// not one is `usage` that does not echo it.
    #[test]
    fn skill_show_takes_each_reference_by_name_and_refuses_others() {
        for (stem, path, text) in roost_agent_install::skill_files::references() {
            assert_eq!(skill_document(Some(stem)), Ok((stem, text)), "{path}");
        }
        let error = skill_document(Some("no-such-ref")).expect_err("unknown");
        assert_eq!(error.code(), "usage");
        assert!(!error.message().contains("no-such-ref"), "{error:?}");
        assert_eq!(skill_document(Some("SKILL")).map(|(t, _)| t).ok(), None);
    }

    /// Bare `skill` parses with no subcommand; with `--json` it is `usage`
    /// naming `skill show --json`; an unknown word parses as `Unknown` and
    /// is not in the message.
    #[test]
    fn bare_skill_is_help_and_an_unknown_verb_is_fixed_usage() {
        let Args { command, json, .. } = parse(&["skill"]).expect("bare skill parses");
        assert!(!json);
        assert!(matches!(command, Cmd::Skill { cmd: None }), "{command:?}");

        let error = run_skill(None, true).expect_err("--json alone");
        assert_eq!(error.code(), "usage");
        assert!(error.message().contains("skill show --json"), "{error:?}");

        for argv in [
            &["skill", "bogus"][..],
            &["skill", "bogus", "--json"],
            &["--json", "skill", "bogus"],
        ] {
            let Args { command, .. } = parse(argv).unwrap_or_else(|e| panic!("{argv:?}: {e}"));
            let Cmd::Skill {
                cmd: Some(SkillCmd::Unknown(words)),
            } = command
            else {
                panic!("{argv:?} is not an unknown skill verb: {command:?}");
            };
            assert_eq!(words[0], "bogus");
        }
        assert!(!UNKNOWN_SKILL_VERB.contains("bogus"));
    }

    #[test]
    fn a_reader_that_hangs_up_on_skill_is_not_a_failure() {
        struct Refuses(std::io::ErrorKind);
        impl Write for Refuses {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(self.0.into())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        assert_eq!(
            write_skill(
                &mut Refuses(std::io::ErrorKind::BrokenPipe),
                false,
                "roost",
                "x"
            ),
            Ok(0)
        );
        let error = write_skill(
            &mut Refuses(std::io::ErrorKind::StorageFull),
            false,
            "roost",
            "x",
        )
        .expect_err("a full disk is a failure");
        assert_eq!(error.code(), "failed");
    }

    /// AC6: the binary and the schema bundle it is generated from cannot
    /// drift — `schema_pin_test.rs` pins the checked-in file to the same
    /// [`roost_ipc::schema::bundle_json`], so this closes the loop from
    /// `roostctl`'s own `include_str!` back to the generator.
    #[test]
    fn schema_prints_the_bundle_json_byte_for_byte() {
        let mut printed = Vec::new();
        assert_eq!(write_schema(&mut printed), Ok(0));
        let printed = String::from_utf8(printed).expect("the schema is UTF-8");
        assert_eq!(printed, roost_ipc::schema::bundle_json());
    }

    #[test]
    fn a_reader_that_hangs_up_on_schema_is_not_a_failure() {
        struct Refuses(std::io::ErrorKind);
        impl Write for Refuses {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(self.0.into())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        assert_eq!(
            write_schema(&mut Refuses(std::io::ErrorKind::BrokenPipe)),
            Ok(0)
        );
        let error = write_schema(&mut Refuses(std::io::ErrorKind::StorageFull))
            .expect_err("a full disk is a failure");
        assert_eq!(error.code(), "failed");
    }

    #[test]
    fn the_plugin_manifests_carry_proxs_fields_at_the_workspace_version() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let read = |rel: &str| {
            std::fs::read_to_string(root.join(rel)).unwrap_or_else(|e| panic!("{rel}: {e}"))
        };
        let cargo = read("Cargo.toml");
        let (_, package) = cargo
            .split_once("\n[workspace.package]\n")
            .expect("a [workspace.package] table");
        let version = package
            .lines()
            .take_while(|line| !line.starts_with('['))
            .find_map(|line| {
                let (key, value) = line.split_once('=')?;
                (key.trim() == "version").then(|| value.trim().trim_matches('"'))
            })
            .expect("[workspace.package] version");

        let plugin: serde_json::Value =
            serde_json::from_str(&read(".claude-plugin/plugin.json")).expect("plugin.json");
        assert_eq!(plugin["name"], "roost");
        assert_eq!(plugin["version"], version);
        assert_eq!(plugin["repository"], "https://github.com/charliek/roost");
        for key in ["description", "homepage", "license"] {
            assert!(
                plugin[key].as_str().is_some_and(|value| !value.is_empty()),
                "plugin.json {key}"
            );
        }
        assert!(
            plugin["author"]["name"]
                .as_str()
                .is_some_and(|name| !name.is_empty()),
            "plugin.json author.name"
        );
        assert!(
            plugin["keywords"]
                .as_array()
                .is_some_and(|keywords| keywords.iter().any(|k| k == "roost")),
            "plugin.json keywords"
        );

        let marketplace: serde_json::Value =
            serde_json::from_str(&read(".claude-plugin/marketplace.json"))
                .expect("marketplace.json");
        assert_eq!(marketplace["name"], "roost");
        assert_eq!(marketplace["plugins"][0]["name"], "roost");
        assert_eq!(marketplace["plugins"][0]["source"], "./");
    }

    // ------------------------------------------------------------------
    // Verb coverage: every leaf verb has a documented spelling
    // ------------------------------------------------------------------

    /// `docs/reference/cli.md`, from this crate's manifest dir — same
    /// two-pop walk `roost-ipc`'s `docs_name_every_op_test.rs` uses,
    /// duplicated rather than shared because this crate is a binary
    /// with no lib target a cross-crate `tests/*_test.rs` could link
    /// against (CLAUDE.md), so the check has to live inline here.
    fn cli_md_path() -> PathBuf {
        let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        assert!(p.pop()); // pop "roost-cli"
        assert!(p.pop()); // pop "crates"
        p.push("docs");
        p.push("reference");
        p.push("cli.md");
        p
    }

    /// `docs/reference/cli.md`'s text, or `None` with a loud `eprintln!`
    /// when the source tree has no `docs/` directory (a packaged
    /// build) — same shape as `docs_name_every_op_test.rs::read_ipc_md`.
    fn read_cli_md() -> Option<String> {
        read_cli_md_at(&cli_md_path())
    }

    fn read_cli_md_at(path: &Path) -> Option<String> {
        match std::fs::read_to_string(path) {
            Ok(text) => Some(text),
            Err(err) => {
                eprintln!(
                    "SKIP: docs/reference/cli.md not found at {} ({err}) - this \
                     looks like a packaged build with no `docs/` directory, so \
                     the verb-coverage check is skipped.",
                    path.display()
                );
                None
            }
        }
    }

    /// Every backtick code span in `doc`, fenced ```code blocks``` first
    /// stripped out. A fenced block is a usage *example* — it shows a
    /// verb, but does not document it the way an inline span or a
    /// heading does, and counting it would let a verb mentioned only in
    /// a `bash` block under `## Usage` pass without ever getting its own
    /// section. A heading counts because a Markdown heading is still a
    /// line of text carrying an inline code span, same as prose.
    fn backtick_spans_outside_fences(doc: &str) -> Vec<String> {
        let mut spans = Vec::new();
        let mut in_fence = false;
        for line in doc.lines() {
            if line.trim_start().starts_with("```") {
                in_fence = !in_fence;
                continue;
            }
            if in_fence {
                continue;
            }
            let mut rest = line;
            while let Some(start) = rest.find('`') {
                let after = &rest[start + 1..];
                let Some(end) = after.find('`') else {
                    break;
                };
                spans.push(after[..end].to_string());
                rest = &after[end + 1..];
            }
        }
        spans
    }

    /// A leaf path is documented when some span either *is* it
    /// (`` `schema` ``) or *starts with* it followed by a space
    /// (`` `tab open --project-id 1` ``, `` `agent install claude` ``) —
    /// wide enough to accept a span carrying flags or a placeholder
    /// after the verb, strict enough that a span merely containing the
    /// words somewhere in the middle of a sentence does not count.
    ///
    /// The path itself never carries a `roostctl ` prefix: `leaf_verbs`
    /// names each verb the way a user types it *after* `roostctl`
    /// (`"tab report"`, not `"roostctl tab report"`), and that is also
    /// how `cli.md` already spells every heading and inline mention —
    /// `## \`tab report\``, `` `tab open` / `close` / … ``, and so on.
    /// A grouped heading like that one only spells its *first* leaf in
    /// full; `tab close`/`send`/`resize`/`reorder`/`dump` each need
    /// their own span in the section's prose, which is what this test
    /// enforces on them same as anywhere else.
    fn leaf_is_documented(name: &str, spans: &[String]) -> bool {
        spans
            .iter()
            .any(|span| span == name || span.starts_with(&format!("{name} ")))
    }

    /// AC9: every leaf `roostctl` verb has a spelled-out, backticked
    /// mention on `cli.md` — the reference a reviewer or an agent reads
    /// to find out a verb exists. Guarded at `> 20` leaves so a walk
    /// that silently returned nothing (a clap upgrade that renames the
    /// trait method, say) cannot pass vacuously.
    #[test]
    fn every_leaf_verb_is_documented_in_cli_md() {
        let Some(doc) = read_cli_md() else {
            return;
        };
        let leaves = leaf_verbs();
        assert!(
            leaves.len() > 20,
            "only {} leaf verbs found by leaf_verbs() - the walk has \
             drifted and this test would pass vacuously",
            leaves.len()
        );
        let spans = backtick_spans_outside_fences(&doc);
        let missing: Vec<String> = leaves
            .into_iter()
            .map(|(name, _)| name)
            .filter(|name| !leaf_is_documented(name, &spans))
            .collect();
        assert!(
            missing.is_empty(),
            "docs/reference/cli.md has no backtick code span for: {}. Every \
             leaf verb needs one naming it exactly, or starting with it \
             followed by a space - a heading counts, so does an inline \
             mention in prose; a fenced bash usage example does not.",
            missing.join(", ")
        );
    }

    #[test]
    fn read_cli_md_skips_loudly_over_a_missing_file() {
        // Pins the skip path itself, same as
        // `docs_name_every_op_test.rs`'s sibling test: point at a path
        // that cannot exist and confirm `None`, so a future refactor of
        // `read_cli_md_at` cannot quietly turn the skip into a panic.
        let bogus = Path::new("/nonexistent/does-not-exist/cli.md");
        assert!(read_cli_md_at(bogus).is_none());
    }
}
