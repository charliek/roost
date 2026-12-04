//! `roostctl host` — manage the client-side saved-host registry
//! (host-sessions HS-2, plan 037 C1).
//!
//! Six verbs — `add`, `list`, `remove`, `connect`, `disconnect`,
//! `status` — each driving the same `host.*` op the UI's own palette row
//! does, so the CLI can never diverge from what a click does (plan 037
//! §3.5's ops-parity rule).
//!
//! `Stop Session` is the one palette verb with no equivalent here: it
//! goes straight onto the host's own queue as `session.stop`, so there
//! is no client-side `host.*` op for a CLI to drive yet.
//!
//! Unlike `session`, a saved host is **client-side UI state**
//! (`Workspace::hosts`), not the session daemon's own workspace — so
//! these verbs address the ordinary UI socket (`main.rs`'s `UiSocket`,
//! through the ordinary target selector), never the session profile.

use std::collections::HashMap;

use clap::Subcommand;

use roost_ipc::messages::{
    host_update_state, ops, BuildStatus, HostAddParams, HostAddResult, HostConnectParams,
    HostConnectionResult, HostDisconnectParams, HostListResult, HostRemoveParams, HostStatus,
    HostStatusParams, HostStatusResult, HostUpdateStatus,
};
use roost_ipc::ssh;
use roost_ui_model::session_update;

use crate::error::CliError;
use crate::UiSocket;

#[derive(Subcommand, Debug)]
pub enum HostCmd {
    /// Save a new host. `--target` is an SSH destination (`workbox`,
    /// `user@host`, `ssh://host:port`), a local socket path
    /// (`/tmp/roost.sock`, `./roost.sock`), or `localhost` for this
    /// machine's own session.
    ///
    /// Registry-only by default: this does not reach `--target` at all,
    /// so a host that is merely down saves cleanly (the Hosts sidebar's
    /// dot reflects that at the next connect attempt). What it always
    /// checks is that the string *means* something — a target that
    /// cannot be classified is refused rather than saved as a host
    /// nothing can ever connect to.
    ///
    /// `--verify` goes further and asks `--target` for a
    /// `session.identify` first — over `ssh` or over the socket,
    /// whichever it names — refusing to save on an unreachable or
    /// incompatible session, mirroring the Add Host dialog's
    /// "Add & Connect" validation.
    Add {
        /// The name the sidebar shows for the host.
        #[arg(long)]
        label: String,
        /// Where the host's session is: an SSH destination, a socket
        /// path, or `localhost`.
        #[arg(long)]
        target: String,
        /// Ask `--target` for a `session.identify` first, and refuse to
        /// save a host that does not answer as a compatible session.
        #[arg(long, default_value_t = false)]
        verify: bool,
    },
    /// List saved hosts, with the connection state each one is in.
    ///
    /// The state column is a best-effort second call (`host.status`):
    /// a UI that refuses it prints `state=?` rather than failing the
    /// listing, because the registry is what this verb promised.
    /// `--json` stays the registry alone — a script that wants state
    /// asks the op that owns it, `host status --json`.
    List,
    /// Report every saved host's live connection state — the settled
    /// answer `host connect` is too early to give.
    ///
    /// `--id` narrows it to one host. `--json` prints the op's own
    /// result verbatim, which is the contract a script reads
    /// (`generation`, `reason`, `rollup`, `retry`); the human form is
    /// `id  label  state  rollup`.
    Status {
        /// Report only this host. `host list` shows ids.
        #[arg(long)]
        id: Option<String>,
    },
    /// Forget a saved host by id.
    Remove {
        /// The saved host's id. `host list` shows ids.
        #[arg(long)]
        id: String,
    },
    /// Connect a saved host by id. It displaces nobody, and on localhost
    /// it starts the session if it is not already running. Returns once
    /// the attempt is under way — watch the sidebar or poll `host status`
    /// for the settled state.
    Connect {
        /// The saved host's id. `host list` shows ids.
        #[arg(long)]
        id: String,
    },
    /// Drop a saved host's connection. Never stops the session: its
    /// shells keep running and reconnecting picks them back up.
    Disconnect {
        /// The saved host's id. `host list` shows ids.
        #[arg(long)]
        id: String,
    },
}

/// Run a `host` verb against the UI socket.
pub async fn run(cmd: &HostCmd, ui: &mut UiSocket<'_>, json: bool) -> Result<i32, CliError> {
    match cmd {
        HostCmd::Add {
            label,
            target,
            verify,
        } => add(ui, label, target, *verify, json).await,
        HostCmd::List => list(ui, json).await,
        HostCmd::Status { id } => status(ui, id.as_deref(), json).await,
        HostCmd::Remove { id } => remove(ui, id, json).await,
        HostCmd::Connect { id } | HostCmd::Disconnect { id } => {
            connection(ui, op_for(cmd), id, json).await
        }
    }
}

async fn add(
    ui: &mut UiSocket<'_>,
    label: &str,
    target: &str,
    verify: bool,
    json: bool,
) -> Result<i32, CliError> {
    // Before anything is dialed and before anything is saved: a target
    // the classifier cannot read is not a host that is merely down, it
    // is a string nothing will ever connect to. The refusal is its own
    // message, written for this reader (`host:22`, a leading `-`, an
    // empty target) — the same one the Add Host dialog shows.
    let transport =
        ssh::classify(target).map_err(|error| CliError::Usage(format!("host add: {error:#}")))?;
    // Reached directly — this is the session, not the UI socket.
    // `verify_transport` is the same call the Add Host dialog's "Add &
    // Connect" makes, so `--verify` cannot promise a different bar than
    // the dialog does (plan 037 §3.5), and it is bounded either way it
    // goes, so an unreachable target fails rather than hanging
    // `roostctl`.
    if verify {
        ssh::verify_transport(&transport).await.map_err(|err| {
            CliError::Connection(format!("host add: {target} did not verify: {err:#}"))
        })?;
    }
    let resp: HostAddResult = ui
        .call(
            ops::HOST_ADD,
            HostAddParams {
                label: label.to_string(),
                target: target.to_string(),
            },
        )
        .await?;
    if json {
        crate::print_json(&resp)?;
        return Ok(0);
    }
    outln!(
        "added host {} — {} -> {}",
        resp.host.id,
        resp.host.label,
        resp.host.target
    );
    Ok(0)
}

async fn list(ui: &mut UiSocket<'_>, json: bool) -> Result<i32, CliError> {
    let resp: HostListResult = ui.call(ops::HOST_LIST, serde_json::json!({})).await?;
    if json {
        // Deliberately the registry alone: two ops' answers merged
        // under one key would leave a script unable to say which one
        // it read. `host status --json` is where state lives.
        crate::print_json(&resp)?;
        return Ok(0);
    }
    if resp.hosts.is_empty() {
        outln!("no saved hosts");
        return Ok(0);
    }
    // Best-effort, and only for the human form: a UI too old for the op,
    // or an engine answering headless, still owes the reader the
    // registry it asked for.
    let states: HashMap<String, String> = ui
        .call::<_, HostStatusResult>(ops::HOST_STATUS, HostStatusParams::default())
        .await
        .map(|status| status.hosts.into_iter().map(|h| (h.id, h.state)).collect())
        .unwrap_or_default();
    for h in &resp.hosts {
        let last = h.last_connected.as_deref().unwrap_or("never");
        let state = states.get(&h.id).map(String::as_str).unwrap_or("?");
        outln!(
            "{}  {}  target={}  state={}  last_connected={}",
            h.id,
            h.label,
            h.target,
            state,
            last
        );
    }
    Ok(0)
}

/// `host status` — the read-side twin of `connect`'s reply.
///
/// `--json` prints the op's result unaltered, so a script reads the
/// same contract the functional harness asserts on over the wire: a CLI
/// that reshaped it would be a second wire format to keep in step. The
/// human form is the four fields a person reads off the sidebar.
async fn status(ui: &mut UiSocket<'_>, id: Option<&str>, json: bool) -> Result<i32, CliError> {
    let resp: HostStatusResult = ui
        .call(
            ops::HOST_STATUS,
            HostStatusParams {
                id: id.map(str::to_string),
            },
        )
        .await?;
    if json {
        crate::print_json(&resp)?;
    } else if resp.hosts.is_empty() {
        outln!("no saved hosts");
    } else {
        for h in &resp.hosts {
            for line in status_lines(h) {
                outln!("{line}");
            }
        }
    }
    Ok(0)
}

/// The sentence printed when a live connection's session pins a
/// different libghostty build than this client (plan 056 §3.7) —
/// verbatim, so a script `grep`ing the human form can match on it.
const REDUCED_FIDELITY_LINE: &str =
    "    reduced fidelity: this Roost and the session pin different libghostty builds; \
     update or restart the session from the sidebar";

/// The human form of one `host status` row, as lines of text — split out
/// from `status` so it is assertable without a socket or stdout
/// capture.
///
/// Keyed on `h.connect.reduced_fidelity`, **not** `payload_kind`: a
/// build-skewed session is at reduced fidelity from the moment it
/// connects, before any tab has attached to prove it (plan 056 §3.1).
fn status_lines(h: &HostStatus) -> Vec<String> {
    let mut lines = Vec::new();
    let rollup = h.rollup.as_deref().unwrap_or("");
    let mut line = format!("{}  {}  {}  {}", h.id, h.label, h.state, rollup)
        .trim_end()
        .to_string();
    if let Some(update) = &h.update {
        line.push_str("  ");
        line.push_str(&update_summary(update));
    }
    lines.push(line);
    // The band caps its line at 60 characters, so an ssh family's
    // sentence (a changed host key, say) is ellipsized there; when the
    // rollup did not carry the whole reason, print it in full
    // underneath.
    if let Some(reason) = h.reason.as_deref().filter(|r| !rollup.contains(r)) {
        lines.push(format!("    {reason}"));
    }
    // The operator's copy of a settled launch failure (the three rungs
    // the locate ladder tried) is only ever here and in the log.
    if let Some(detail) = h.detail.as_deref() {
        for line in detail.lines() {
            lines.push(format!("    {line}"));
        }
    }
    // While a rung is armed, `reason` above *is* the countdown text and
    // the `rollup.contains(reason)` filter usually suppresses it, so
    // this is the only place in the human form the classified failure
    // family (plan 044 §3.3) appears. A bare bridge EOF — the usual
    // shape of an outage's first rung — carries no family, so an armed
    // retry with no reason is ordinary and prints nothing (plan 060
    // §3.1, #401).
    if let Some(reason) = h.retry.as_ref().and_then(|r| r.reason.as_deref()) {
        lines.push(format!("    armed because: {reason}"));
    }
    if h.connect.as_ref().is_some_and(|c| c.reduced_fidelity) {
        lines.push(REDUCED_FIDELITY_LINE.to_string());
    }
    if let Some(why) = h
        .update
        .as_ref()
        .and_then(|update| update.restart.why.as_deref())
    {
        lines.push(format!("    no restart: {}", restart_why(why)));
    }
    lines
}

fn label_of(build: &BuildStatus) -> String {
    session_update::describe_parts(&build.version, build.dev, build.sha.as_deref())
}

/// The session's version and where it stands, e.g.
/// `session 0.0.21 (0.0.22 available)` (plan 076 D7).
fn update_summary(update: &HostUpdateStatus) -> String {
    let session = label_of(&update.session);
    let client = label_of(&update.client);
    let note = match update.state.as_str() {
        host_update_state::UP_TO_DATE => "up to date".to_string(),
        host_update_state::AVAILABLE => format!("{client} available"),
        // As the menu's line: an ssh host names the build it installed,
        // localhost the build a restart would run; with neither known
        // and no restart either, the `no restart:` line says it all.
        host_update_state::STAGED => {
            let restart = update.restart.offered;
            let named = match (&update.staged, &update.restart.target) {
                (Some(staged), _) => Some(format!("{} installed", label_of(staged))),
                (None, Some(target)) => Some(format!(
                    "{} available",
                    session_update::describe_parts(
                        &target.version,
                        target.dev,
                        target.sha.as_deref()
                    )
                )),
                (None, None) => None,
            };
            match (named, restart) {
                (Some(named), true) => format!("{named}, restart to use it"),
                (Some(named), false) => named,
                (None, true) => "restart to use a matching build".to_string(),
                (None, false) => return format!("session {session}"),
            }
        }
        host_update_state::REQUIRED => format!("{client} needed to connect"),
        host_update_state::SESSION_NEWER if update.blocked == Some(true) => {
            "update this Roost to connect".to_string()
        }
        host_update_state::SESSION_NEWER => "newer than this Roost".to_string(),
        host_update_state::UNORDERED => format!("this Roost {client}"),
        host_update_state::UNKNOWN => return "session version unknown".to_string(),
        other => other.to_string(),
    };
    format!("session {session} ({note})")
}

/// The menu's wording for a wire `why`; an unknown one passes through.
fn restart_why(why: &str) -> &str {
    match session_update::Why::from_wire(why) {
        Some(known) => known.reason(),
        None => why,
    }
}

async fn remove(ui: &mut UiSocket<'_>, id: &str, json: bool) -> Result<i32, CliError> {
    let result: serde_json::Value = ui
        .call(ops::HOST_REMOVE, HostRemoveParams { id: id.to_string() })
        .await?;
    if json {
        crate::print_json(&result)?;
    } else {
        outln!("removed host {id}");
    }
    Ok(0)
}

/// Which `host.*` op a verb drives. Split out so the arg → op mapping
/// is assertable without a socket: plan 037 §7's ops-parity claim is
/// "every palette verb has a `roostctl host` equivalent driving the
/// **same op**", and a test that only checked the subcommand parses
/// would not have checked that.
///
/// `run` dispatches the two connection verbs through it rather than
/// naming their ops again, so the test below is asserting the mapping
/// the CLI actually uses.
fn op_for(cmd: &HostCmd) -> &'static str {
    match cmd {
        HostCmd::Add { .. } => ops::HOST_ADD,
        HostCmd::List => ops::HOST_LIST,
        HostCmd::Status { .. } => ops::HOST_STATUS,
        HostCmd::Remove { .. } => ops::HOST_REMOVE,
        HostCmd::Connect { .. } => ops::HOST_CONNECT,
        HostCmd::Disconnect { .. } => ops::HOST_DISCONNECT,
    }
}

/// `connect` and `disconnect` differ only in the op they name and the
/// state they report back, so they share one body — `{id}` in,
/// `{host, state}` out.
///
/// Each op is sent its **own** params type even though both are `{id}`
/// today. They are not the same struct: `HostConnectParams` carries a
/// test-only field, `HostDisconnectParams` is `deny_unknown_fields`, and
/// serializing the former for the latter made `host disconnect` work
/// only for as long as that field kept a `skip_serializing_if`.
async fn connection(
    ui: &mut UiSocket<'_>,
    op: &str,
    id: &str,
    json: bool,
) -> Result<i32, CliError> {
    let resp: HostConnectionResult = if op == ops::HOST_DISCONNECT {
        ui.call(op, HostDisconnectParams { id: id.to_string() })
            .await?
    } else {
        ui.call(
            op,
            HostConnectParams {
                id: id.to_string(),
                ..Default::default()
            },
        )
        .await?
    };
    if json {
        crate::print_json(&resp)?;
    } else {
        outln!("{}  {}  {}", resp.host.id, resp.host.label, resp.state);
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use roost_ipc::messages::{
        HostConnectStatus, HostRestartStatus, RestartTargetStatus, RetrySchedule,
    };

    /// A throwaway root so `clap` parses the subcommand exactly as
    /// `roostctl host …` does, without dragging the real `Cli` (and its
    /// global target-selector flags) into this file's tests.
    #[derive(Parser, Debug)]
    struct Root {
        #[command(subcommand)]
        host: HostCmd,
    }

    fn parse(args: &[&str]) -> HostCmd {
        let mut argv = vec!["host"];
        argv.extend_from_slice(args);
        Root::parse_from(argv).host
    }

    #[test]
    fn every_verb_maps_to_its_own_host_op() {
        for (args, op) in [
            ("add --label l --target t", ops::HOST_ADD),
            ("list", ops::HOST_LIST),
            ("status", ops::HOST_STATUS),
            ("status --id abc", ops::HOST_STATUS),
            ("remove --id abc", ops::HOST_REMOVE),
            ("connect --id abc", ops::HOST_CONNECT),
            ("disconnect --id abc", ops::HOST_DISCONNECT),
        ] {
            let cmd = parse(&args.split(' ').collect::<Vec<_>>());
            assert_eq!(op_for(&cmd), op, "roostctl host {args}");
        }
    }

    /// The two connection verbs address a host by its saved id — the
    /// same handle `host list` prints and the sidebar's ↻ row carries.
    /// A label would be ambiguous the moment two hosts share one.
    #[test]
    fn connection_verbs_carry_the_saved_id() {
        match parse(&["connect", "--id", "3f9a2b7c1d4e4f5a"]) {
            HostCmd::Connect { id } => assert_eq!(id, "3f9a2b7c1d4e4f5a"),
            other => panic!("expected connect, got {other:?}"),
        }
        match parse(&["disconnect", "--id", "3f9a2b7c1d4e4f5a"]) {
            HostCmd::Disconnect { id } => assert_eq!(id, "3f9a2b7c1d4e4f5a"),
            other => panic!("expected disconnect, got {other:?}"),
        }
    }

    /// `--id` is optional on `status` alone: the op's default is every
    /// saved host, and a verb that demanded an id would make the listing
    /// form — the one a harness polls — unreachable.
    #[test]
    fn status_narrows_only_when_asked() {
        assert!(matches!(parse(&["status"]), HostCmd::Status { id: None }));
        match parse(&["status", "--id", "3f9a2b7c1d4e4f5a"]) {
            HostCmd::Status { id } => {
                assert_eq!(id.as_deref(), Some("3f9a2b7c1d4e4f5a"));
            }
            other => panic!("expected status, got {other:?}"),
        }
    }

    /// Every spelling the help text offers classifies, so the CLI cannot
    /// advertise a form its own pre-flight rejects. (Which strings the
    /// pre-flight *refuses*, and what it says about them, is
    /// `roost_ipc::ssh::classify`'s own contract and is pinned there.)
    #[test]
    fn every_target_form_the_help_text_names_classifies() {
        let _env = crate::TEST_ENV.blocking_lock();
        let help = HostCmd::augment_subcommands(clap::Command::new("host"))
            .find_subcommand("add")
            .expect("host add")
            .clone()
            .render_long_help()
            .to_string();
        for form in ["workbox", "user@host", "ssh://host:port", "localhost"] {
            assert!(help.contains(form), "the help text must name {form:?}");
        }
        for target in [
            "workbox",
            "user@host",
            "ssh://host:2222",
            "localhost",
            "/tmp/roost.sock",
            "./roost.sock",
        ] {
            ssh::classify(target).unwrap_or_else(|error| panic!("{target:?}: {error}"));
        }
    }

    /// `--verify` is opt-in: the default save is registry-only, so a
    /// typo'd socket path still saves and the sidebar's dot is what
    /// reports it (documented in `reference/cli.md`).
    #[test]
    fn add_verifies_only_when_asked() {
        assert!(matches!(
            parse(&["add", "--label", "l", "--target", "t"]),
            HostCmd::Add { verify: false, .. },
        ));
        assert!(matches!(
            parse(&["add", "--label", "l", "--target", "t", "--verify"]),
            HostCmd::Add { verify: true, .. },
        ));
    }

    /// A live, reduced-fidelity row's human form gains the fidelity
    /// line verbatim (plan 056 §3.7), keyed on `connect.reduced_fidelity`
    /// alone — not on whether a tab has attached.
    #[test]
    fn status_lines_print_reduced_fidelity_verbatim_when_live_and_skewed() {
        let host = HostStatus {
            id: "abc".to_string(),
            label: "workbox".to_string(),
            state: "connected".to_string(),
            connect: Some(HostConnectStatus {
                session_id: "s1".to_string(),
                reduced_fidelity: true,
                resumed: false,
                from_revision: None,
            }),
            ..Default::default()
        };
        assert_eq!(
            status_lines(&host),
            vec![
                "abc  workbox  connected".to_string(),
                REDUCED_FIDELITY_LINE.to_string(),
            ],
        );
    }

    /// A live, full-fidelity row prints no such line.
    #[test]
    fn status_lines_omit_reduced_fidelity_when_live_and_exact() {
        let host = HostStatus {
            id: "abc".to_string(),
            label: "workbox".to_string(),
            state: "connected".to_string(),
            connect: Some(HostConnectStatus {
                session_id: "s1".to_string(),
                reduced_fidelity: false,
                resumed: false,
                from_revision: None,
            }),
            ..Default::default()
        };
        assert_eq!(
            status_lines(&host),
            vec!["abc  workbox  connected".to_string()],
        );
    }

    /// Not live at all — no `connect` object — prints no such line
    /// either, whatever the last-known fidelity was.
    #[test]
    fn status_lines_omit_reduced_fidelity_when_not_live() {
        let host = HostStatus {
            id: "abc".to_string(),
            label: "workbox".to_string(),
            state: "disconnected".to_string(),
            connect: None,
            ..Default::default()
        };
        assert_eq!(
            status_lines(&host),
            vec!["abc  workbox  disconnected".to_string()],
        );
    }

    fn update(state: &str, session: &str, client: &str) -> HostUpdateStatus {
        let build = |version: &str| BuildStatus {
            version: version.to_string(),
            ..Default::default()
        };
        HostUpdateStatus {
            state: state.to_string(),
            session: build(session),
            client: build(client),
            restart: HostRestartStatus {
                offered: true,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    /// Plan 076 D7: the row's line names the session's version and where
    /// it stands against this client.
    #[test]
    fn status_lines_name_the_sessions_version_and_where_it_stands() {
        let row = |update: HostUpdateStatus| {
            status_lines(&HostStatus {
                id: "abc".to_string(),
                label: "mini3".to_string(),
                state: "connected".to_string(),
                update: Some(update),
                ..Default::default()
            })
        };
        let first = |update| row(update)[0].clone();

        assert_eq!(
            first(update("available", "0.0.21", "0.0.22")),
            "abc  mini3  connected  session 0.0.21 (0.0.22 available)"
        );
        assert_eq!(
            first(update("up-to-date", "0.0.22", "0.0.22")),
            "abc  mini3  connected  session 0.0.22 (up to date)"
        );
        let mut staged = update("staged", "0.0.21", "0.0.21");
        staged.restart.target = Some(RestartTargetStatus {
            version: "0.0.22".to_string(),
            source: "bundled".to_string(),
            ..Default::default()
        });
        assert_eq!(
            first(staged),
            "abc  mini3  connected  session 0.0.21 (0.0.22 available, restart to use it)"
        );

        // Review finding 1, ssh: the rung holds 0.0.23 speaking another
        // protocol. The line names what is installed, not this client,
        // and promises no restart.
        let mut rung = update("staged", "0.0.21", "0.0.22");
        rung.staged = Some(BuildStatus {
            version: "0.0.23".to_string(),
            ..Default::default()
        });
        rung.restart = HostRestartStatus {
            offered: false,
            why: Some("incompatible".to_string()),
            target: None,
        };
        assert_eq!(
            row(rung),
            vec![
                "abc  mini3  connected  session 0.0.21 (0.0.23 installed)".to_string(),
                "    no restart: its roost-session can't talk to this Roost".to_string(),
            ]
        );
        // Review finding 1, localhost at reduced fidelity with its
        // candidate gone: nothing is available, only the reason.
        let mut gone = update("staged", "0.0.22", "0.0.22");
        gone.restart = HostRestartStatus {
            offered: false,
            why: Some("missing".to_string()),
            target: None,
        };
        let lines = row(gone);
        assert_eq!(lines[0], "abc  mini3  connected  session 0.0.22");
        assert!(lines[1].starts_with("    no restart: "), "{lines:?}");
        assert!(!lines.concat().contains("available"), "{lines:?}");
        let mut blocked = update("session-newer", "0.0.23", "0.0.22");
        blocked.blocked = Some(true);
        assert_eq!(
            first(blocked),
            "abc  mini3  connected  session 0.0.23 (update this Roost to connect)"
        );
        let mut unordered = update("unordered", "0.0.22", "0.0.22");
        unordered.session.dev = true;
        unordered.session.sha = Some("a1b2c3d".to_string());
        unordered.client.dev = true;
        assert_eq!(
            first(unordered),
            "abc  mini3  connected  session 0.0.22 dev a1b2c3d (this Roost 0.0.22 dev)"
        );

        let mut older = update("session-newer", "0.0.23", "0.0.22");
        older.restart = HostRestartStatus {
            offered: false,
            why: Some("older".to_string()),
            target: None,
        };
        assert_eq!(
            row(older),
            vec![
                "abc  mini3  connected  session 0.0.23 (newer than this Roost)".to_string(),
                "    no restart: its roost-session is older".to_string(),
            ]
        );
    }

    /// An armed retry that carries a classified failure family prints
    /// `armed because:` after the reason/detail lines and before the
    /// reduced-fidelity line — the ordering plan 060 §3.1 (#401) pins.
    #[test]
    fn status_lines_print_armed_because_after_detail_before_reduced_fidelity() {
        let host = HostStatus {
            id: "abc".to_string(),
            label: "workbox".to_string(),
            state: "reconnecting".to_string(),
            reason: Some("reconnecting in 8s (3/10)".to_string()),
            detail: Some("rung 1: timed out\nrung 2: connection refused".to_string()),
            retry: Some(RetrySchedule {
                delay_ms: 8000,
                attempt: Some(3),
                budget: Some(10),
                reason: Some("host key changed".to_string()),
                ..Default::default()
            }),
            connect: Some(HostConnectStatus {
                session_id: "s1".to_string(),
                reduced_fidelity: true,
                resumed: false,
                from_revision: None,
            }),
            ..Default::default()
        };
        assert_eq!(
            status_lines(&host),
            vec![
                "abc  workbox  reconnecting".to_string(),
                "    reconnecting in 8s (3/10)".to_string(),
                "    rung 1: timed out".to_string(),
                "    rung 2: connection refused".to_string(),
                "    armed because: host key changed".to_string(),
                REDUCED_FIDELITY_LINE.to_string(),
            ],
        );
    }

    /// An armed retry with no classified family (a bare bridge EOF, the
    /// usual first rung of an outage) prints no `armed because` line.
    #[test]
    fn status_lines_omit_armed_because_when_retry_has_no_reason() {
        let host = HostStatus {
            id: "abc".to_string(),
            label: "workbox".to_string(),
            state: "reconnecting".to_string(),
            retry: Some(RetrySchedule {
                delay_ms: 2000,
                reason: None,
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(
            status_lines(&host),
            vec!["abc  workbox  reconnecting".to_string()],
        );
    }

    /// An unrelated `HostStatus::reason` (no `retry` at all) never
    /// leaks into the `armed because` line — it reads `retry.reason`
    /// only, never `HostStatus::reason`.
    #[test]
    fn status_lines_omit_armed_because_when_not_armed() {
        let host = HostStatus {
            id: "abc".to_string(),
            label: "workbox".to_string(),
            state: "disconnected".to_string(),
            reason: Some("some unrelated reason".to_string()),
            retry: None,
            ..Default::default()
        };
        assert_eq!(
            status_lines(&host),
            vec![
                "abc  workbox  disconnected".to_string(),
                "    some unrelated reason".to_string(),
            ],
        );
    }
}
