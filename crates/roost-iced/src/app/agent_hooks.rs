//! The agent switches and the retire, off the UI thread (plan 046 §3.7,
//! DL-38).
//!
//! Roost connects every agent without writing its config: Claude Code
//! and OpenCode through the tab environment, Codex, Grok and the rest
//! over OSC 7501. What is left here is the once-per-process retire of
//! the hook entries an older Roost wrote, its one-time toast, the
//! Agent Integration card's status walk, and `agent.set_hooks`, which
//! writes the switches.
//!
//! # Why none of this runs on the UI thread
//!
//! Each of them reads or writes files in the user's home under an
//! advisory `flock`, and can block on another Roost — the CLI, a
//! `roost-session` — doing the same. Iced's `update`/`view` is the winit
//! event-loop thread; a `flock` taken there freezes the window. So the
//! work goes to the runtime's **blocking** pool and the answer comes back
//! on the engine feed, which is the same road every other off-thread
//! result in this app travels.
//!
//! # Why the retire toast is at most once
//!
//! The retire returns the agents whose removal was never announced —
//! `RetireOutcome::unnoticed`, not what this run changed — so a retire
//! done by `roostctl agent ensure` is still said here, once. The toast
//! goes up first and `retire::mark_noticed` follows it: a crash in
//! between loses the toast rather than repeating it.

use roost_agent::Agent;
use roost_agent_install::{Guard, Home, InstallError, Mode};
use roost_engine::ipc::HostOpFailure;
use roost_ipc::codes;
use roost_ipc::messages::{
    AgentHooksOutcome, AgentHooksSkipped, AgentSetHooksAgents, AgentSetHooksResult,
};
use roost_ui_model::config::{AgentHooks, AgentIntegration, AgentSwitches};

use super::agent_hooks_dialog::AgentHooksDraft;
use crate::engine_feed::{EngineFeed, EngineFeedSender};

#[derive(Debug)]
pub(crate) struct HookProblem {
    /// `None` when the whole retire failed before it reached an agent.
    pub agent: Option<Agent>,
    pub detail: String,
}

/// Start the retire, once per process. `window_opened` runs on every
/// focus and unfocus, so the latch is what keeps it to one.
///
/// It waits while the local tabs run on a `roost-session`
/// (`defer_retire`): that session may be an older build whose tabs get
/// no env delivery, and a v4 session retires at its own start.
pub(crate) fn spawn_retire(
    retire_started: &mut bool,
    runtime: &tokio::runtime::Handle,
    feed: &EngineFeedSender,
    defer_retire: bool,
) {
    if std::mem::replace(retire_started, true) {
        return;
    }
    let feed = feed.clone();
    let guard = Guard::from_env();
    runtime.spawn_blocking(move || {
        feed.send(EngineFeed::AgentRetire(retire_blocking(
            guard,
            defer_retire,
        )));
    });
}

/// What the startup retire had to say, as the UI needs it.
#[derive(Debug, Default)]
pub(crate) struct AgentRetired {
    /// Agents whose retire removed entries and was never announced.
    pub unnoticed: Vec<Agent>,
    /// Entries left in place, which `roostctl agent status` names.
    pub leftovers: usize,
    pub problems: Vec<HookProblem>,
    pub deferred: bool,
    /// This run carried `agent-hooks = off` over: the one-time "they stay
    /// off" notice, naming the installed agents it would now connect.
    pub carried_off: Option<Vec<Agent>>,
    /// Claude is on, its organization's policy keeps the plugin out, and
    /// the user has not been told since the policy started to.
    pub policy_notice: bool,
}

fn retire_blocking(guard: Guard, defer: bool) -> AgentRetired {
    let home = match Home::from_env() {
        Ok(home) => home,
        Err(error) => {
            return AgentRetired {
                problems: vec![HookProblem {
                    agent: None,
                    detail: error.to_string(),
                }],
                ..AgentRetired::default()
            }
        }
    };
    let mut retired = retire_outcome(roost_agent_install::retire(&home, guard, defer));
    if let Some(stay_off) = &mut retired.carried_off {
        stay_off.extend(
            [Agent::Claude, Agent::Opencode]
                .into_iter()
                .filter(|agent| home.is_present(*agent)),
        );
    }
    AgentRetired {
        policy_notice: policy_notice_due(&home),
        ..retired
    }
}

/// The sideload policy's notice, read without a probe of this process's
/// own: the tab environment's probe records its verdict, and the managed
/// files are read here.
fn policy_notice_due(home: &Home) -> bool {
    use roost_agent_install::tab_env::{self, PolicyNotice};
    let claude_on = roost_agent_install::retire::switches(home)
        .is_ok_and(|switches| switches.on(Agent::Claude));
    let policy = claude_on
        .then(|| tab_env::claude_policy_here(home))
        .flatten();
    match tab_env::policy_notice(claude_on, policy.as_ref(), tab_env::policy_noticed(home)) {
        PolicyNotice::Show => true,
        PolicyNotice::Forget => {
            if let Err(error) = tab_env::forget_policy_noticed(home) {
                tracing::warn!(%error, "could not clear the Claude policy toast's mark");
            }
            false
        }
        PolicyNotice::Nothing => false,
    }
}

fn retire_outcome(
    outcome: Result<roost_agent_install::RetireOutcome, InstallError>,
) -> AgentRetired {
    match outcome {
        Ok(outcome) => AgentRetired {
            unnoticed: outcome.unnoticed,
            leftovers: outcome.leftovers.len(),
            carried_off: outcome.carried_off.then(Vec::new),
            problems: outcome
                .errors
                .into_iter()
                .map(|failure| HookProblem {
                    agent: Some(failure.agent),
                    detail: failure.error.to_string(),
                })
                .chain(outcome.key_error.map(|error| HookProblem {
                    agent: None,
                    detail: error.to_string(),
                }))
                .collect(),
            deferred: outcome.deferred,
            ..AgentRetired::default()
        },
        // The harness fence: nothing to retire, nothing to say.
        Err(InstallError::TestModeRefused) => AgentRetired::default(),
        Err(error) => AgentRetired {
            problems: vec![HookProblem {
                agent: None,
                detail: error.to_string(),
            }],
            ..AgentRetired::default()
        },
    }
}

/// What the menu item is called, in every sentence that points at it.
const SETTINGS: &str = "Agent Integration…";

const BACKUP: &str = "backup in ~/.config/roost/agent-backups";

/// The one-time sentence for an upgrade: the agents whose file entries
/// the retire removed, connected now through the tab environment or
/// reporting on their own, and how many entries were left for `agent
/// status` to name. An upgrader who had said `off` (`carried_off`, the
/// installed agents Roost could now connect) hears instead that those
/// agents can connect without editing files, and stay off.
pub(crate) fn retire_line(
    agents: &[Agent],
    leftovers: usize,
    carried_off: Option<&[Agent]>,
) -> Option<String> {
    let label = |agent: &Agent| roost_ui_model::agent_palette::agent_display_name(agent.source());
    let mut line = match carried_off {
        Some(stay_off) if !stay_off.is_empty() => {
            let names: Vec<&str> = stay_off.iter().map(label).collect();
            let (its, stays, it) = if names.len() == 1 {
                ("its", "It stays", "it")
            } else {
                ("their", "They stay", "them")
            };
            let mut line = format!(
                "Roost can now connect {} without editing {its} settings files. {stays} off; \
                 turn {it} on under {SETTINGS}",
                names.join(" and ")
            );
            if !agents.is_empty() {
                line.push_str(&format!(
                    ". Roost also removed hook entries it had added earlier ({BACKUP})"
                ));
            }
            line
        }
        _ if agents.is_empty() => return None,
        Some(_) => format!("Roost removed hook entries it had added earlier ({BACKUP})"),
        None => {
            let names = |kinds: &[Agent]| -> Vec<&str> {
                agents
                    .iter()
                    .filter(|a| kinds.contains(a))
                    .map(label)
                    .collect()
            };
            let env = names(&[Agent::Claude, Agent::Opencode]);
            let own = names(&[Agent::Codex, Agent::Grok]);
            let retired = names(&roost_agent::RETIRED_AGENTS);
            let mut clauses = Vec::new();
            if !env.is_empty() {
                let (verb, their) = if env.len() == 1 {
                    ("connects", "its")
                } else {
                    ("connect", "their")
                };
                clauses.push(format!(
                    "{} now {verb} to Roost without changes to {their} settings files",
                    env.join(" and ")
                ));
            }
            if !own.is_empty() {
                let (verb, their) = if own.len() == 1 {
                    ("reports", "its")
                } else {
                    ("report", "their")
                };
                clauses.push(format!(
                    "{} {verb} {their} status on {their} own",
                    own.join(" and ")
                ));
            }
            if !retired.is_empty() {
                clauses.push(format!(
                    "{}'s CLI updates to Grok Build, which reports on its own",
                    retired.join(" and ")
                ));
            }
            let lead = if clauses.is_empty() {
                "Roost no longer needs its hook entries".to_string()
            } else {
                clauses.join(", and ")
            };
            format!(
                "{lead}. Roost removed the entries it had added ({BACKUP}). {SETTINGS} to change"
            )
        }
    };
    if leftovers > 0 {
        line.push_str(&format!(
            ". Roost left {leftovers} entr{} it can't be sure it added: roostctl agent status \
             lists {}",
            if leftovers == 1 { "y" } else { "ies" },
            if leftovers == 1 { "it" } else { "them" }
        ));
    }
    Some(line)
}

/// Said once while the policy holds; doctor keeps the line.
pub(crate) const POLICY_LINE: &str = "Claude Code isn't connected: your organization's Claude \
     policy blocks plugin folders. Its status still shows from the terminal";

/// Record that the policy notice was shown, off the UI thread.
pub(crate) fn spawn_mark_policy_noticed(runtime: &tokio::runtime::Handle) {
    runtime.spawn_blocking(|| {
        let result = Home::from_env().and_then(|home| {
            roost_agent_install::tab_env::mark_policy_noticed(&home)
                .map_err(|e| InstallError::io(home.roost_config_dir(), e))
        });
        if let Err(error) = result {
            tracing::warn!(%error, "could not record that the Claude policy toast was shown");
        }
    });
}

/// Flip the retire's `noticed` for the agents the toast just named.
pub(crate) fn spawn_mark_retired(runtime: &tokio::runtime::Handle, agents: Vec<Agent>) {
    if agents.is_empty() {
        return;
    }
    runtime.spawn_blocking(move || {
        let result = Home::from_env()
            .and_then(|home| roost_agent_install::retire::mark_noticed(&home, &agents).map(|_| ()));
        if let Err(error) = result {
            tracing::warn!(%error, "could not record that the agent retire toast was shown");
        }
    });
}

/// One queued `agent.set_hooks`, and the machinery that keeps two of
/// them in the order the user asked for (#490, plan 065 §3.5).
///
/// # Why a queue and not a mutex
///
/// Each request rewrites the `agent-hooks` key outright, so two applies
/// that overlap decide the file between them. A `tokio::sync::Mutex` is
/// fair in *acquisition-attempt* order, which is the order independently
/// spawned tasks happen to reach it — not the order the requests
/// arrived. The ticket is taken on the main thread at receipt and one
/// worker drains the queue, so "last request wins" means the user's last
/// gesture, not whichever task the runtime polled last.
pub(crate) struct AgentHooksApply {
    pub ticket: u64,
    pub mode: Mode,
    /// [`SetRequest::skipped`]. Not the worker's business beyond
    /// reporting them: `set_hooks` replaces the keys with what was
    /// applied.
    pub skipped: Vec<AgentHooksSkipped>,
    pub guard: Guard,
    pub reply: super::HostOpReply<AgentSetHooksResult>,
}

/// The one worker every `agent.set_hooks` goes through.
#[derive(Debug, Clone)]
pub(crate) struct AgentHooksApplies {
    tx: tokio::sync::mpsc::UnboundedSender<AgentHooksApply>,
}

impl AgentHooksApplies {
    pub(crate) fn spawn(
        runtime: &tokio::runtime::Handle,
        feed: EngineFeedSender,
    ) -> AgentHooksApplies {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<AgentHooksApply>();
        runtime.spawn(async move {
            // Awaited inline: the next apply does not start until this
            // one has written the key and answered its caller.
            while let Some(apply) = rx.recv().await {
                apply_set_hooks(apply, &feed).await;
            }
        });
        AgentHooksApplies { tx }
    }

    pub(crate) fn send(&self, apply: AgentHooksApply) {
        if let Err(tokio::sync::mpsc::error::SendError(apply)) = self.tx.send(apply) {
            let _ = apply.reply.send(Err(HostOpFailure::new(
                codes::INTERNAL,
                "the agent-hooks worker went away".to_string(),
            )));
        }
    }
}

/// How long the **first** apply of this process is held before it
/// writes, so a test can send a second one behind it and prove the file
/// lands in request order.
///
/// Gated on `ROOST_TEST_MODE=1` like every other harness seam here, and
/// read per call so a jailed UI launched with it set is the only thing
/// that can slow down.
fn apply_delay(ticket: u64) -> Option<std::time::Duration> {
    if ticket != 1 || std::env::var("ROOST_TEST_MODE").as_deref() != Ok("1") {
        return None;
    }
    let ms: u64 = std::env::var("ROOST_TEST_AGENT_HOOKS_DELAY_MS")
        .ok()?
        .parse()
        .ok()?;
    Some(std::time::Duration::from_millis(ms))
}

/// Make the apply holding this ticket refuse **before it writes
/// anything**, so a test can pin what a *superseded* apply still owes
/// the running config when the apply that superseded it lands nothing.
///
/// A seam rather than the real thing because the real thing cannot be
/// scheduled: the one worker runs applies back to back, so there is no
/// moment at which a test could take `config.lock` between two of them
/// — and that refusal, mid-queue and after an earlier apply succeeded,
/// is exactly the interleaving [`super::App::agent_hooks_applied`]
/// reasons about. Gated on `ROOST_TEST_MODE=1` like [`apply_delay`].
fn apply_refusal(ticket: u64) -> Option<String> {
    if std::env::var("ROOST_TEST_MODE").as_deref() != Ok("1") {
        return None;
    }
    let refused: u64 = std::env::var("ROOST_TEST_AGENT_HOOKS_REFUSE_TICKET")
        .ok()?
        .parse()
        .ok()?;
    (refused == ticket).then(|| "config.lock is busy (test seam)".to_string())
}

async fn apply_set_hooks(apply: AgentHooksApply, feed: &EngineFeedSender) {
    let AgentHooksApply {
        ticket,
        mode,
        skipped,
        guard,
        reply,
    } = apply;
    if let Some(delay) = apply_delay(ticket) {
        tokio::time::sleep(delay).await;
    }
    let local = match apply_refusal(ticket) {
        Some(refused) => Err(refused),
        None => tokio::task::spawn_blocking(move || set_hooks_blocking(ticket, &mode, guard))
            .await
            .unwrap_or_else(|error| Err(format!("the agent-hooks write did not finish: {error}"))),
    };
    let mut done = match local {
        Ok(done) => done,
        Err(message) => {
            // Reported to the caller, which is the boundary that handles
            // it; the log line is for the launches where the caller was
            // a dialog nobody was watching.
            tracing::warn!(error = %message, "agent.set_hooks could not set this machine's agent switches");
            let _ = reply.send(Err(HostOpFailure::new(codes::INTERNAL, message)));
            return;
        }
    };
    if let Some(message) = &done.error {
        // The first key landed and the second did not (#491): the caller
        // hears the failure, and the main thread still takes the keys.
        let _ = reply.send(Err(HostOpFailure::new(codes::INTERNAL, message.clone())));
        feed.send(EngineFeed::AgentHooksSet(Box::new(done)));
        return;
    }
    done.outcome.skipped.extend(skipped);
    let _ = reply.send(Ok(AgentSetHooksResult {
        config_path: done.config_path.clone(),
        local: done.outcome.clone(),
        hosts: Vec::new(),
    }));
    feed.send(EngineFeed::AgentHooksSet(Box::new(done)));
}

/// What one read-only status walk found, on its way to the card.
pub(crate) struct AgentHooksSurvey {
    /// Which survey this is. A survey reads every agent's files, so two
    /// can be in flight at once — a second palette activation while the
    /// first still walks. The app keeps the id it is waiting for and
    /// drops anything else, so a stale result cannot replace the card
    /// the user is looking at.
    pub id: u64,
    pub result: Result<AgentHooksDraft, String>,
}

/// Read every agent's status for the card, off the UI thread.
///
/// Off the thread for this module's own reason — see its header:
/// `status` opens every agent's config files, and the card re-runs it on
/// every open.
pub(crate) fn spawn_survey(
    id: u64,
    fallback: AgentSwitches,
    runtime: &tokio::runtime::Handle,
    feed: &EngineFeedSender,
) {
    let feed = feed.clone();
    runtime.spawn_blocking(move || {
        feed.send(EngineFeed::AgentHooksSurvey(Box::new(AgentHooksSurvey {
            id,
            result: survey_blocking(&fallback),
        })));
    });
}

/// The blocking half of the survey.
///
/// The keys are re-read from disk rather than taken from the running
/// UI's snapshot: this process is not their only writer, and opening the
/// card is exactly when a key changed by `roostctl agent set --local` has
/// to be what the switches show.
fn survey_blocking(fallback: &AgentSwitches) -> Result<AgentHooksDraft, String> {
    let home = Home::from_env().map_err(|error| error.to_string())?;
    let switches = switches_on_disk(fallback);
    let resolved = Mode::from_config(&switches.legacy).unwrap_or_else(|| Mode::Allow(Vec::new()));
    let mut statuses = roost_agent_install::status(&home, &resolved).map_err(|e| e.to_string())?;
    statuses.retain(|status| roost_agent::ALL_AGENTS.contains(&status.agent));
    for status in &mut statuses {
        status.on = switches.on(status.agent);
    }
    let claude_blocked = roost_agent_install::tab_env::claude_policy_here(&home)
        .is_some_and(|policy| policy.blocks());
    Ok(AgentHooksDraft::new(&statuses, claude_blocked))
}

/// Both agent keys **as they are on disk right now**. Absent is unanswered, which is a real
/// state and not a failure; an unreadable config falls back to what this
/// process already believes, because failing to read is not a reason to
/// say something different.
fn switches_on_disk(fallback: &AgentSwitches) -> AgentSwitches {
    let Some(path) = roost_ui_model::config::config_path() else {
        return fallback.clone();
    };
    match std::fs::read_to_string(&path) {
        Ok(text) => AgentSwitches::read(&text),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => AgentSwitches::default(),
        Err(error) => {
            tracing::warn!(path = %path.display(), %error, "could not re-read the agent keys");
            fallback.clone()
        }
    }
}

/// What one `agent.set_hooks` resolved to on this machine.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct SetRequest {
    /// `None` when the list named **only** agents this build does not
    /// connect: there is nothing to write, so the op answers `ok` with
    /// everything skipped and touches no key.
    pub mode: Option<Mode>,
    /// The names reported back as `skipped`: `"unknown"` for a name this
    /// build has no [`Agent`] for, `"retired"` for one it no longer
    /// connects (DL-38). An older client still sends `cursor`, and that
    /// is no reason to refuse the rest of its answer.
    pub skipped: Vec<AgentHooksSkipped>,
}

/// What `agent.set_hooks` asks for, or the `invalid-param` it is refused
/// with before anything is written (plan 064 §3.4, reshaped by 065
/// §3.1).
///
/// The same rule `session.set_agent_hooks` draws on a host: a name this
/// binary does not know is **skipped**, not a refusal (the why, once, in
/// `roost-session`'s `agent_hooks` module doc). What is still refused is
/// a request with no content: an empty list, or a blank element. The one
/// difference from the host op is that `off` arrives here as its own
/// wire spelling instead of as a word in the list.
pub(crate) fn resolve_set(agents: &AgentSetHooksAgents) -> Result<SetRequest, String> {
    let names = match agents {
        AgentSetHooksAgents::Off => {
            return Ok(SetRequest {
                mode: Some(Mode::Off),
                skipped: Vec::new(),
            })
        }
        AgentSetHooksAgents::List(names) => names,
    };
    // Checked before `resolve_names`, which skips blanks: skipping is
    // right for a human-typed CLI list and wrong on a wire, where a
    // blank element can only be a bug in the client.
    if names.iter().any(|name| name.trim().is_empty()) {
        return Err("agent.set_hooks: `agents` carries an empty name".to_string());
    }
    if names.is_empty() {
        return Err(format!(
            "agent.set_hooks requires a non-empty `agents` ({}) or the word \"off\"",
            roost_agent_install::agent_names()
        ));
    }
    let (mut agents, unknown) =
        roost_agent_install::resolve_names(names.iter().map(String::as_str));
    let mut skipped = AgentHooksSkipped::unknown(&unknown);
    agents.retain(|agent| {
        let retired = roost_agent::RETIRED_AGENTS.contains(agent);
        if retired {
            skipped.push(AgentHooksSkipped {
                agent: agent.source().to_string(),
                reason: "retired".to_string(),
            });
        }
        !retired
    });
    Ok(SetRequest {
        mode: (!agents.is_empty()).then_some(Mode::Allow(agents)),
        skipped,
    })
}

/// What one local `agent.set_hooks` did to this machine, on its way back
/// to the main thread.
pub(crate) struct AgentHooksSet {
    /// Which apply this is (plan 065 §3.5). The main thread takes the
    /// number at receipt; see [`super::App::agent_hooks_applied`] for
    /// what it gates.
    pub ticket: u64,
    pub config_path: String,
    /// Empty but for [`SetRequest::skipped`]: no agent file is written.
    pub outcome: AgentHooksOutcome,
    /// The `agent-hooks` shadow this machine now has: always `off`, so no
    /// older build puts an entry back.
    pub key: AgentHooks,
    /// The `agent-integration` value written beside it.
    pub integration: Option<AgentIntegration>,
    /// Set when the run failed after it wrote `agent-integration`
    /// ([`roost_agent_install::InstallError::AfterKey`]). The caller is
    /// answered with this error; the main thread still takes the keys.
    pub error: Option<String>,
}

/// The blocking half of `agent.set_hooks`: the two key writes, under the
/// install lock. Only a failure that wrote no key is an `Err`.
pub(crate) fn set_hooks_blocking(
    ticket: u64,
    mode: &Mode,
    guard: Guard,
) -> Result<AgentHooksSet, String> {
    let home = Home::from_env().map_err(|error| error.to_string())?;
    set_hooks_in(&home, ticket, mode, guard)
}

/// [`set_hooks_blocking`] against an explicit [`Home`] — the seam the
/// tests drive.
fn set_hooks_in(
    home: &Home,
    ticket: u64,
    mode: &Mode,
    guard: Guard,
) -> Result<AgentHooksSet, String> {
    let integration = roost_agent_install::retire::integration_from(&mode.to_config());
    let error = match roost_agent_install::set_hooks(home, mode, guard) {
        Ok(_) => None,
        Err(error @ InstallError::AfterKey { .. }) => Some(error.to_string()),
        Err(error) => return Err(error.to_string()),
    };
    Ok(AgentHooksSet {
        ticket,
        config_path: home.config_path().display().to_string(),
        outcome: AgentHooksOutcome::default(),
        key: AgentHooks::Off,
        integration: AgentIntegration::parse(&integration),
        error,
    })
}

/// This machine's agent toast: the retire's sentence and the policy
/// line, on one banner.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct AgentHooksToast {
    /// [`retire_line`]'s sentence, when the retire removed entries.
    pub retire: Option<String>,
    /// The agents `retire` names, whose retire is flipped to noticed.
    pub retired: Vec<Agent>,
    /// [`POLICY_LINE`], when it is due; showing it marks it noticed.
    pub policy: Option<&'static str>,
}

impl AgentHooksToast {
    /// One banner line, the retire first.
    pub(crate) fn text(&self) -> String {
        [self.retire.as_deref(), self.policy]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(". ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use roost_ui_model::config::RoostConfig;

    /// An upgrader whose entries were retired hears what replaced them;
    /// one who had said `off` hears that the agents stay off.
    #[test]
    fn the_upgrade_toast_says_what_replaced_the_entries() {
        assert_eq!(retire_line(&[], 0, None), None);
        let line = retire_line(&[Agent::Claude, Agent::Codex], 0, None).unwrap();
        assert!(
            line.starts_with(
                "Claude Code now connects to Roost without changes to its settings files, \
                 and Codex reports its status on its own. Roost removed the entries"
            ),
            "{line}"
        );
        assert!(line.ends_with("Agent Integration… to change"), "{line}");

        let both = [Agent::Claude, Agent::Opencode];
        let off = retire_line(&[], 0, Some(&both)).unwrap();
        assert!(off.contains("connect Claude Code and OpenCode"), "{off}");
        assert!(off.contains("They stay off"), "{off}");
        assert!(!off.contains("removed"), "nothing was removed: {off}");
        let off = retire_line(&[Agent::Claude], 2, Some(&both)).unwrap();
        assert!(off.contains("Roost also removed hook entries"), "{off}");
        assert!(off.ends_with("roostctl agent status lists them"), "{off}");
    }

    /// Cursor's entries go because its CLI became Grok Build (DL-38),
    /// and the toast says that rather than "connected without a file".
    #[test]
    fn a_retired_cursor_is_named_as_grok_build() {
        let line = retire_line(&[Agent::Cursor], 0, None).unwrap();
        assert!(
            line.starts_with(
                "Cursor's CLI updates to Grok Build, which reports on its own. Roost removed the \
                 entries"
            ),
            "{line}"
        );
        let line = retire_line(&[Agent::Codex, Agent::Cursor], 0, None).unwrap();
        assert!(
            line.starts_with(
                "Codex reports its status on its own, and Cursor's CLI updates to Grok Build"
            ),
            "{line}"
        );
    }

    /// The "they stay off" notice names only the installed agents Roost
    /// could connect, and says nothing when there are none.
    #[test]
    fn the_stay_off_notice_names_only_installed_agents() {
        let off = retire_line(&[], 0, Some(&[Agent::Opencode])).unwrap();
        assert!(
            off.starts_with(
                "Roost can now connect OpenCode without editing its settings files. It stays off"
            ),
            "{off}"
        );
        assert!(!off.contains("Claude"), "{off}");
        assert_eq!(retire_line(&[], 0, Some(&[])), None);
        let removed = retire_line(&[Agent::Codex], 0, Some(&[])).unwrap();
        assert!(!removed.contains("stay off"), "{removed}");
        assert!(
            removed.starts_with("Roost removed hook entries"),
            "{removed}"
        );
    }

    /// The policy notice joins the one banner, after the rest.
    #[test]
    fn the_policy_notice_rides_the_banner() {
        let toast = AgentHooksToast {
            retire: retire_line(&[Agent::Grok], 0, None),
            policy: Some(POLICY_LINE),
            ..AgentHooksToast::default()
        };
        assert!(toast.text().ends_with(POLICY_LINE), "{}", toast.text());
        assert!(toast.text().starts_with("Grok reports"), "{}", toast.text());
    }

    fn set(agents: &[&str]) -> Result<SetRequest, String> {
        resolve_set(&AgentSetHooksAgents::List(
            agents.iter().map(|s| (*s).to_string()).collect(),
        ))
    }

    fn resolved(mode: Option<Mode>, unknown: &[&str]) -> Result<SetRequest, String> {
        let unknown: Vec<String> = unknown.iter().map(|s| (*s).to_string()).collect();
        Ok(SetRequest {
            mode,
            skipped: AgentHooksSkipped::unknown(&unknown),
        })
    }

    #[test]
    fn agent_set_hooks_takes_a_list_or_the_word_off() {
        assert_eq!(
            set(&["claude", "codex"]),
            resolved(Some(Mode::Allow(vec![Agent::Claude, Agent::Codex])), &[])
        );
        assert_eq!(
            resolve_set(&AgentSetHooksAgents::Off),
            resolved(Some(Mode::Off), &[])
        );
    }

    /// A name this build does not know is skipped and the rest is
    /// applied (plan 065 §3.1). A list of *only* such names resolves to
    /// no mode at all, which is how the op answers `ok` having written
    /// nothing.
    #[test]
    fn agent_set_hooks_skips_the_names_this_build_cannot_wire() {
        assert_eq!(
            set(&["claude", "gemini"]),
            resolved(Some(Mode::Allow(vec![Agent::Claude])), &["gemini"])
        );
        assert_eq!(set(&["gemini", "amp"]), resolved(None, &["gemini", "amp"]));
    }

    /// A retired agent is skipped as `"retired"` and the rest applied; a
    /// list of only retired and unknown names writes nothing.
    #[test]
    fn agent_set_hooks_skips_a_retired_agent() {
        let retired = |agent: &str| AgentHooksSkipped {
            agent: agent.to_string(),
            reason: "retired".to_string(),
        };
        assert_eq!(
            set(&["claude", "cursor"]),
            Ok(SetRequest {
                mode: Some(Mode::Allow(vec![Agent::Claude])),
                skipped: vec![retired("cursor")],
            })
        );
        let only = set(&["cursor", "gemini"]).unwrap();
        assert_eq!(only.mode, None);
        assert_eq!(
            only.skipped,
            [
                AgentHooksSkipped::unknown(&["gemini".to_string()]),
                vec![retired("cursor")]
            ]
            .concat()
        );
    }

    /// The two shapes that are bugs in the caller rather than answers.
    #[test]
    fn agent_set_hooks_refuses_an_empty_list_or_a_blank_name() {
        assert!(set(&[]).unwrap_err().contains("non-empty"));
        assert!(set(&["  "]).unwrap_err().contains("empty name"));
        assert!(set(&["claude", ""]).unwrap_err().contains("empty name"));
        assert!(set(&["gemini", ""]).unwrap_err().contains("empty name"));
    }

    /// A set writes the switches and an `off` shadow, and nothing else:
    /// no agent file, and nothing for any host.
    #[test]
    fn a_set_writes_the_switches_and_an_off_shadow() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home::rooted(dir.path());
        let mode = Mode::Allow(vec![Agent::Claude, Agent::Codex]);

        let done = set_hooks_in(&home, 3, &mode, Guard::PERMITTED).unwrap();
        assert_eq!(done.error, None);
        assert_eq!(done.ticket, 3);
        assert_eq!(done.outcome, AgentHooksOutcome::default());
        let config = RoostConfig::parse(&std::fs::read_to_string(home.config_path()).unwrap());
        assert_eq!(done.key, AgentHooks::Off);
        assert_eq!(config.agent_hooks, AgentHooks::Off);
        assert_eq!(done.integration, config.agent_integration);
        let switches = AgentSwitches {
            integration: config.agent_integration,
            legacy: config.agent_hooks,
        };
        assert!(switches.on(Agent::Claude) && switches.on(Agent::Codex));
        assert!(!switches.on(Agent::Grok) && !switches.on(Agent::Opencode));
        assert!(!home.record_path().exists(), "no agent file was wired");
    }

    /// A refusal before the key write stays an `Err`: there is no key to
    /// take.
    #[test]
    fn a_set_refused_before_the_key_write_is_not_a_result() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home::rooted(dir.path());
        let fenced = Guard {
            test_mode: true,
            forced: false,
        };

        let refused = set_hooks_in(&home, 1, &Mode::Allow(vec![Agent::Claude]), fenced);
        assert!(refused.is_err());
        assert!(!home.config_path().exists());
    }
}
