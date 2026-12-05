//! The host half of `session.set_agent_hooks` (plan 046 §3.4, plan 064
//! §3.3), and the retire a host runs at its own start.
//!
//! `roost-engine` decodes the op; the answer is made here, in the one
//! process that links the install engine. The engine never depends on
//! `roost-agent-install` — it is linked into the UI processes too.
//!
//! **A raise writes nothing.** Since DL-38 Roost connects no agent by a
//! file: Claude Code and OpenCode take the host's tab environment, Codex
//! and Grok report over OSC 7501, and Cursor is retired. A client of
//! this release never sends the op; an older one still does on every
//! connect, and gets a successful answer that names each agent it raised
//! as skipped — `no file needed` for a name this host knows, `unknown`
//! for one it does not (plan 065 §3.1) — so it has nothing to retry and
//! nothing to report as a failure. The host's own `config.conf` is
//! never touched by a client.

use roost_agent_install::{Guard, Home, SkipReason};
use roost_engine::ipc::{AgentHooksError, AgentHooksHandle, AgentHooksRequest};
use roost_ipc::messages::{AgentHooksOutcome, AgentHooksSkipped};
use tracing::{info, warn};

/// Retire the file entries this build no longer needs, once, on this
/// host's own `$HOME`, so a host comes clean at its first start even if
/// no upgraded client connects. On a thread of its own: it takes the
/// config lock and must never hold up serving.
pub fn spawn_retire() {
    let spawned = std::thread::Builder::new()
        .name("agent-retire".into())
        .spawn(|| {
            let outcome = Home::from_env()
                .and_then(|home| roost_agent_install::retire(&home, Guard::from_env(), false));
            match outcome {
                Ok(outcome) => {
                    if let Some(error) = &outcome.key_error {
                        warn!(%error, "agent retire could not write config.conf");
                    }
                    info!(
                        retired = ?outcome.retired.iter().map(|a| a.source()).collect::<Vec<_>>(),
                        leftovers = outcome.leftovers.len(),
                        errors = outcome.errors.len(),
                        "agent retire finished"
                    )
                }
                Err(roost_agent_install::InstallError::TestModeRefused) => {}
                Err(error) => warn!(%error, "agent retire failed"),
            }
        });
    if let Err(error) = spawned {
        warn!(%error, "could not start the agent retire");
    }
}

/// The callback `IpcHandler::with_agent_hooks` takes.
pub fn handle() -> AgentHooksHandle {
    AgentHooksHandle::new(|request: AgentHooksRequest| async move { answer(&request) })
}

/// The reply to one raise from an older client. See this module's doc.
fn answer(request: &AgentHooksRequest) -> Result<AgentHooksOutcome, AgentHooksError> {
    check_names(&request.agents)?;
    let (agents, unknown) =
        roost_agent_install::resolve_names(request.agents.iter().map(String::as_str));
    info!(
        client = %request.client,
        agents = ?request.agents,
        "an older client raised this host's agent hooks; nothing is written"
    );
    let mut skipped: Vec<AgentHooksSkipped> = agents
        .iter()
        .map(|agent| AgentHooksSkipped {
            agent: agent.source().to_string(),
            reason: SkipReason::NoFileNeeded.to_string(),
        })
        .collect();
    skipped.extend(AgentHooksSkipped::unknown(&unknown));
    Ok(AgentHooksOutcome {
        skipped,
        ..AgentHooksOutcome::default()
    })
}

/// The two shapes of `agents` that are bugs in the client rather than
/// states a host should absorb, as the `invalid-param` they are refused
/// with.
///
/// An empty list means the client had nothing to raise, and a client
/// with nothing to raise does not send the op at all. A name no agent
/// answers to is *not* in this group — see this module's own doc.
fn check_names(names: &[String]) -> Result<(), AgentHooksError> {
    // Checked before `resolve_names`, which skips blanks: skipping is
    // right for a human-typed CLI list and wrong here, where a blank
    // element can only be a client bug.
    if names.iter().any(|name| name.trim().is_empty()) {
        return Err(AgentHooksError::InvalidParam(
            "session.set_agent_hooks: `agents` carries an empty name".to_string(),
        ));
    }
    if names.is_empty() {
        return Err(AgentHooksError::InvalidParam(
            "session.set_agent_hooks requires a non-empty `agents`: a client with \
             nothing to raise does not send the op"
                .to_string(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(agents: &[&str]) -> AgentHooksRequest {
        AgentHooksRequest {
            agents: agents.iter().map(|s| (*s).to_string()).collect(),
            client: "charlie-mbp".into(),
        }
    }

    fn skipped(agents: &[&str]) -> Vec<(String, String)> {
        let outcome = answer(&request(agents)).expect("an answered raise");
        assert!(outcome.wired.is_empty(), "{outcome:?}");
        assert!(outcome.refreshed.is_empty(), "{outcome:?}");
        assert!(outcome.removed.is_empty(), "{outcome:?}");
        assert!(outcome.errors.is_empty(), "{outcome:?}");
        outcome
            .skipped
            .into_iter()
            .map(|s| (s.agent, s.reason))
            .collect()
    }

    fn pair(agent: &str, reason: &str) -> (String, String) {
        (agent.to_string(), reason.to_string())
    }

    /// What an older client raises — Claude, or Cursor from a client that
    /// still had it on — is answered as needing no file, retired Cursor
    /// included: there is nothing for that client to retry.
    #[test]
    fn a_raise_of_a_known_agent_is_answered_as_no_file_needed() {
        assert_eq!(
            skipped(&["claude", "cursor"]),
            vec![
                pair("claude", "no file needed"),
                pair("cursor", "no file needed")
            ]
        );
    }

    /// A name this host does not know is a skip, not a refusal (plan 065
    /// §3.1), beside the known ones.
    #[test]
    fn an_unknown_agent_name_is_skipped_as_unknown() {
        assert_eq!(
            skipped(&["codex", "gemini"]),
            vec![pair("codex", "no file needed"), pair("gemini", "unknown")]
        );
    }

    /// An empty list, or a blank element, is the client's bug and is
    /// refused as `invalid-param` — named separately so the client can
    /// tell "you sent me nothing" from "one of these is not a name".
    #[test]
    fn an_empty_or_blank_agent_list_is_refused() {
        let refused = |agents: &[&str]| match answer(&request(agents)) {
            Err(AgentHooksError::InvalidParam(message)) => message,
            other => panic!("{agents:?} must be refused as invalid-param: {other:?}"),
        };
        assert!(refused(&[]).contains("non-empty"));
        assert!(refused(&["  "]).contains("empty name"));
        assert!(refused(&["claude", ""]).contains("empty name"));
    }
}
