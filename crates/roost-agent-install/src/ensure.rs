//! `install`, `uninstall`, `set_hooks`, `status` — the explicit verbs.
//!
//! Nothing here runs on its own any more: since DL-38 no agent is
//! connected by a file Roost writes, so there is no startup ensure and
//! no host raise. What is left is what a person asks for by name —
//! write or remove an agent's entries, set the switches — and the
//! read-only status every surface renders.
//!
//! Each writer takes the lock, plans every agent it is responsible for,
//! applies what it planned, and updates the record — in that order,
//! once, under one lock. Planning inside the lock is the point: an
//! atomic rename stops a torn file, but two writers that both *read*
//! before either *wrote* would still lose one of the two writes.
//!
//! [`ConfigLock`] is **not re-entrant**: `flock` belongs to the open
//! file description, so a second acquire on the same path blocks even
//! inside this process. Every entry point here is therefore a thin
//! wrapper that takes the lock once; nothing below that line locks
//! again, and the keys are written through
//! [`roost_ui_model::config::set_key_locked`], which will not compile
//! without a guard.

use std::path::PathBuf;

use roost_agent::{every_agent, Agent, ALL_AGENTS};
use roost_ui_model::config::{AgentHooks, ConfigLock, RoostConfig};

use crate::command::INTEGRATION_VERSION;
use crate::error::{AgentError, AgentSkip, AgentWarning, InstallError, SkipReason};
use crate::home::Home;
use crate::plan::{apply, Guard, InstallPlan, Intent};
use crate::state::{self, Record};
use crate::{claude, codex, cursor, grok, opencode};

/// A set of agent switches, or every agent off.
///
/// What `roostctl agent set` and the Agent Integration card hand to
/// [`set_hooks`], and what [`status`] reports each agent against. It is
/// also the resolved legacy `agent-hooks` key, minus its third state:
/// `Ask` is "nobody has answered", which is not an instruction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mode {
    /// The agents switched on, in [`ALL_AGENTS`] order.
    Allow(Vec<Agent>),
    Off,
}

impl Mode {
    /// The engine's view of a parsed `agent-hooks` key. `None` is
    /// `Ask` — see the type's own doc.
    pub fn from_config(hooks: &AgentHooks) -> Option<Mode> {
        match hooks {
            AgentHooks::Allow { agents, .. } => Some(Mode::Allow(allowed_from(agents))),
            AgentHooks::Off => Some(Mode::Off),
            AgentHooks::Ask => None,
        }
    }

    /// What this mode spells in `config.conf`.
    ///
    /// An empty allow-list spells `off`, not an empty value: an empty
    /// value parses back as `Ask`, which would turn "the user switched
    /// every agent off" into "nobody has answered".
    pub fn to_config(&self) -> AgentHooks {
        match self {
            Mode::Allow(agents) if agents.is_empty() => AgentHooks::Off,
            Mode::Allow(agents) => AgentHooks::allow(agents.iter().map(|a| a.source())),
            Mode::Off => AgentHooks::Off,
        }
    }

    fn allows(&self, agent: Agent) -> bool {
        matches!(self, Mode::Allow(agents) if agents.contains(&agent))
    }
}

/// Config names to agents, in [`roost_agent::every_agent`] order.
///
/// The parser has already split the names it could not resolve out into
/// [`AgentHooks::unknown`], so there is nothing to drop here: this sees
/// only names that answer to an agent.
fn allowed_from(names: &[String]) -> Vec<Agent> {
    every_agent()
        .filter(|agent| names.iter().any(|name| name == agent.source()))
        .collect()
}

/// Resolve a wire message's agent names against the agents this crate
/// can wire: the ones it recognises, and the spellings it does not.
///
/// The unknown half is returned rather than dropped because every
/// caller has something to say about it: the wire ops report it as a
/// `skipped` entry and act on the rest (plan 065 §3.1), `roostctl agent
/// set` refuses the whole list. What none of them may do is drop it
/// silently — that is a Roost that behaves differently with nothing to
/// say why.
pub fn resolve_names<'a>(names: impl IntoIterator<Item = &'a str>) -> (Vec<Agent>, Vec<String>) {
    let mut known = Vec::new();
    let mut unknown = Vec::new();
    for name in names {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            continue;
        }
        match Agent::parse(trimmed) {
            Some(agent) if !known.contains(&agent) => known.push(agent),
            Some(_) => {}
            None => unknown.push(trimmed.to_string()),
        }
    }
    (known, unknown)
}

/// The agent names a switch list accepts, for a caller's error message.
pub fn agent_names() -> String {
    ALL_AGENTS
        .iter()
        .map(|agent| agent.source())
        .collect::<Vec<_>>()
        .join(", ")
}

/// What one `install` / `uninstall` did.
#[derive(Debug, Default)]
pub struct Outcome {
    /// Wired for the first time **in this run**.
    pub wired: Vec<Agent>,
    /// Already wired, brought up to the current integration version.
    pub refreshed: Vec<Agent>,
    /// Wired and current; nothing to do.
    pub current: Vec<Agent>,
    /// Roost's entries taken back out.
    pub removed: Vec<Agent>,
    pub skipped: Vec<AgentSkip>,
    pub errors: Vec<AgentError>,
    pub warnings: Vec<AgentWarning>,
    /// Whether anything at all was written, including the record.
    pub wrote: bool,
}

impl Outcome {
    pub fn is_clean(&self) -> bool {
        self.errors.is_empty()
    }
}

/// Where an agent stands right now, without changing anything.
///
/// Two independent sources, deliberately kept apart. [`Self::wired`] is
/// what Roost's own state record *claims*; [`Self::entries_on_disk`] and
/// [`Self::up_to_date`] are read off the agent's own files. They can
/// disagree — a wiped `~/.config/roost`, a record restored from a backup,
/// a hand-edited settings file — and a reader that trusts either one
/// alone reports a healthy install as broken or a broken one as healthy.
/// Callers render the disagreement; nothing here resolves it.
#[derive(Debug, Clone)]
pub struct Status {
    pub agent: Agent,
    pub present: bool,
    /// The integration version the record says is wired. `None` means
    /// the record has no entry — which is **not** the same as "nothing
    /// is wired"; that is [`Self::entries_on_disk`].
    pub wired: Option<u32>,
    /// Whether the agent's own config actually carries a Roost entry
    /// right now, at any integration version.
    ///
    /// Derived from an *uninstall* plan: it has edits iff there is
    /// something of Roost's in those files to take back out. The install
    /// plan cannot answer this — it is empty only when the entries are
    /// present **and current**, so an older version's entry looks
    /// identical to no entry at all.
    pub entries_on_disk: bool,
    /// True when a fresh `plan` would make no edits.
    pub up_to_date: bool,
    pub noticed: bool,
    /// Whether the `mode` [`status`] was given names this agent.
    pub allowed: bool,
    /// The files this agent's entries live in — what an uninstall
    /// touches. Two of them for codex.
    pub files: Vec<std::path::PathBuf>,
    pub skipped: Option<SkipReason>,
    pub warnings: Vec<crate::error::Warning>,
    /// Switched on in `agent-integration` (or the legacy answer while
    /// that key is absent): what the tab environment and the settings
    /// card go by. Never true for a retired agent.
    pub on: bool,
    /// What the retire did for this agent, with the entries it left.
    pub retired: Option<crate::retire::Retired>,
    /// The retire finished, and an exact Roost entry is back on disk.
    pub came_back: bool,
}

/// An uninstall reads the state record as well as the disk: it is what
/// says which files Roost **created** (and so may delete) and what
/// codex's `[features] hooks` was before Roost set it. Loading it here
/// rather than threading it through every signature keeps
/// [`plan`]'s shape for the callers that only want to look.
fn plan_for(agent: Agent, home: &Home, intent: Intent) -> Result<InstallPlan, InstallError> {
    match (agent, intent) {
        (Agent::Claude, Intent::Install) => claude::plan_install(home),
        (Agent::Claude, Intent::Uninstall) => {
            claude::plan_uninstall(home, &state::prior(home, agent)?)
        }
        (Agent::Codex, Intent::Install) => codex::plan_install(home),
        (Agent::Codex, Intent::Uninstall) => {
            codex::plan_uninstall(home, &state::prior(home, agent)?)
        }
        (Agent::Grok, Intent::Install) => grok::plan_install(home),
        (Agent::Grok, Intent::Uninstall) => grok::plan_uninstall(home),
        (Agent::Cursor, Intent::Install) => cursor::plan_install(home),
        (Agent::Cursor, Intent::Uninstall) => {
            cursor::plan_uninstall(home, &state::prior(home, agent)?)
        }
        (Agent::Opencode, Intent::Install) => opencode::plan_install(home),
        (Agent::Opencode, Intent::Uninstall) => opencode::plan_uninstall(home),
    }
}

/// Plan one agent without holding a lock or writing anything.
///
/// The public half of the plan/apply split: callers that want to *see*
/// the edits — a dry run, a doctor check — use this and never call
/// [`apply`]. `Off` plans the removal; an agent `mode` does not name, or
/// one that is not installed, plans nothing and says why.
pub fn plan(agent: Agent, home: &Home, mode: &Mode) -> Result<InstallPlan, InstallError> {
    match mode {
        Mode::Off => plan_for(agent, home, Intent::Uninstall),
        Mode::Allow(_) if !mode.allows(agent) => Ok(InstallPlan::skip(
            agent,
            Intent::Install,
            SkipReason::NotAllowed,
        )),
        Mode::Allow(_) if !home.is_present(agent) => Ok(InstallPlan::skip(
            agent,
            Intent::Install,
            SkipReason::NotPresent,
        )),
        Mode::Allow(_) => plan_for(agent, home, Intent::Install),
    }
}

/// Set the agent switches to exactly `mode`: `agent-integration` names
/// every agent that is on, and `agent-hooks` — the key an older Roost
/// wires from — says `off`, so no older build puts back an entry the
/// retire took out. No agent file is touched. Returns whether
/// `config.conf` changed.
///
/// `mode.to_config()` and not a union: this *replaces* the switches, so
/// a token this build cannot name goes with the rest of the old value.
/// The user is looking at the list they just chose.
pub fn set_hooks(home: &Home, mode: &Mode, guard: Guard) -> Result<bool, InstallError> {
    guard.check()?;
    let lock = home.config_lock()?;
    let integration = crate::retire::integration_from(&mode.to_config());
    let current = read_hooks(home)?;
    let wrote = write_integration(home, &integration, &lock)?;
    let shadow = write_hooks(home, &current, &AgentHooks::Off, &lock).map_err(|source| {
        InstallError::AfterKey {
            name: "agent-integration",
            key: integration,
            source: Box::new(source),
        }
    })?;
    Ok(wrote || shadow)
}

/// The record, plus an [`Outcome`] carrying anything reading it had to
/// say.
fn start(home: &Home) -> Result<(Record, Outcome), InstallError> {
    let (record, warning) = state::load(home)?;
    let mut outcome = Outcome::default();
    if let Some(warning) = warning {
        // Not attributable to one agent; the first one carries it so the
        // caller's rendering has somewhere to put it.
        outcome.warnings.push(AgentWarning {
            agent: ALL_AGENTS[0],
            warning,
        });
    }
    Ok((record, outcome))
}

fn finish(home: &Home, record: &Record, mut outcome: Outcome) -> Result<Outcome, InstallError> {
    outcome.wrote |= state::save(home, record)?;
    Ok(outcome)
}

/// Wire exactly these agents. Explicit, so it writes whatever the
/// switches say: an agent outside Roost tabs, or the legacy Cursor CLI,
/// which only a hooks file reaches. The retire does not take these out
/// again; it reports them as `came_back`.
pub fn install(
    home: &Home,
    agents: &[Agent],
    by: &str,
    guard: Guard,
) -> Result<Outcome, InstallError> {
    guard.check()?;
    let _lock = home.config_lock()?;
    let (mut record, mut outcome) = start(home)?;
    for agent in agents {
        wire_one(home, *agent, by, guard, &mut record, &mut outcome);
    }
    finish(home, &record, outcome)
}

/// Take Roost's entries back out of exactly these agents, wherever the
/// record says they were written. The switches are left alone: an agent
/// connected without a file has nothing an uninstall is about.
pub fn uninstall(home: &Home, agents: &[Agent], guard: Guard) -> Result<Outcome, InstallError> {
    guard.check()?;
    let _lock = home.config_lock()?;
    let (mut record, mut outcome) = start(home)?;
    for agent in agents {
        unwire_one(home, *agent, guard, &mut record, &mut outcome);
    }
    finish(home, &record, outcome)
}

/// Read-only: what `roostctl agent status` and doctor render, one row
/// per agent with an adapter, retired agents last.
pub fn status(home: &Home, mode: &Mode) -> Result<Vec<Status>, InstallError> {
    let (record, _) = state::load(home)?;
    // Unreadable tombstones cost only the `retired` and `came_back`
    // columns, as they cost the retire's deferral only its notice.
    let tombstones = crate::retire::load(home).unwrap_or_else(|error| {
        tracing::warn!(%error, "agent status without the retire record");
        crate::retire::Tombstones::default()
    });
    // An unreadable config may say `off`, as the tab environment reads it.
    let switches = crate::retire::switches(home)
        .unwrap_or_else(|_| roost_ui_model::config::AgentSwitches::all_off());
    every_agent()
        .map(|agent| {
            let entry = state::entry(&record, agent);
            let present = home.is_present(agent);
            let plan = if present {
                Some(plan_for(agent, home, Intent::Install)?)
            } else {
                None
            };
            // The disk half of the answer. Skipped either way when the
            // agent is absent: there are no files to read.
            let removal = if present {
                Some(plan_for(agent, home, Intent::Uninstall)?)
            } else {
                None
            };
            Ok(Status {
                agent,
                present,
                wired: entry.map(|e| e.integration_version),
                entries_on_disk: removal.is_some_and(|p| !p.is_noop()),
                up_to_date: plan.as_ref().is_some_and(InstallPlan::is_noop),
                noticed: entry.is_some_and(|e| e.noticed),
                allowed: mode.allows(agent),
                files: crate::owned_files(home, agent),
                skipped: match &plan {
                    Some(plan) => plan.skipped.clone(),
                    None => Some(SkipReason::NotPresent),
                },
                warnings: plan.map(|p| p.warnings).unwrap_or_default(),
                on: ALL_AGENTS.contains(&agent) && switches.on(agent),
                retired: tombstones.get(agent.source()).cloned(),
                came_back: present && crate::retire::came_back(home, agent, &tombstones),
            })
        })
        .collect()
}

/// This home's `agent-hooks` key, through the same parser every reader
/// uses.
///
/// An absent `config.conf` is `Ask`, like an absent key. Anything else
/// the filesystem says is returned: a config Roost cannot read is a
/// config it must not overwrite.
fn read_hooks(home: &Home) -> Result<AgentHooks, InstallError> {
    let path = home.config_path();
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(RoostConfig::parse(&text).agent_hooks),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(AgentHooks::Ask),
        Err(e) => Err(InstallError::io(path, e)),
    }
}

/// Write `desired` into the `agent-hooks` key — unless `current`, the
/// key as it stands, already says exactly that: rewriting the user's
/// `config.conf` to the bytes it already holds is churn they would see
/// in a dotfile diff.
fn write_hooks(
    home: &Home,
    current: &AgentHooks,
    desired: &AgentHooks,
    lock: &ConfigLock,
) -> Result<bool, InstallError> {
    if current == desired {
        return Ok(false);
    }
    let path = home.config_path();
    let value = desired
        .to_config_value()
        .expect("only Ask has no config value, and it is never written");
    roost_ui_model::config::set_key_locked(lock, path, "agent-hooks", &value)
        .map_err(|e| InstallError::io(path, e))?;
    Ok(true)
}

/// Write `agent-integration`, unless it already says exactly `value`.
fn write_integration(home: &Home, value: &str, lock: &ConfigLock) -> Result<bool, InstallError> {
    let path = home.config_path();
    let current = crate::retire::switches(home)?.integration;
    if current == roost_ui_model::config::AgentIntegration::parse(value) {
        return Ok(false);
    }
    roost_ui_model::config::set_key_locked(lock, path, "agent-integration", value)
        .map_err(|e| InstallError::io(path, e))?;
    Ok(true)
}

fn wire_one(
    home: &Home,
    agent: Agent,
    by: &str,
    guard: Guard,
    record: &mut Record,
    outcome: &mut Outcome,
) {
    if !home.is_present(agent) {
        outcome.skipped.push(AgentSkip {
            agent,
            reason: SkipReason::NotPresent,
        });
        return;
    }
    let plan = match plan_for(agent, home, Intent::Install) {
        Ok(plan) => plan,
        Err(error) => {
            outcome.errors.push(AgentError { agent, error });
            return;
        }
    };
    collect_warnings(agent, &plan, outcome);
    if let Some(reason) = plan.skipped {
        outcome.skipped.push(AgentSkip { agent, reason });
        return;
    }

    let was_wired = state::entry(record, agent).is_some();
    if plan.is_noop() && was_wired {
        outcome.current.push(agent);
        return;
    }
    // Read off the plan before it is applied: afterwards the files
    // exist and `config.toml` says whatever Roost put there.
    let mut files = plan.files.clone();
    files.extend(still_wired_elsewhere(home, agent, record, &plan.files));
    let wired = state::Wired {
        files,
        created: plan
            .edits
            .iter()
            .filter(|edit| !edit.image.exists() && edit.after.is_some())
            .map(|edit| edit.image.path.clone())
            .collect(),
        codex_features_hooks: (agent == Agent::Codex).then(|| codex::observed_features_flag(home)),
    };
    if let Err(error) = apply(&plan, guard) {
        outcome.errors.push(AgentError { agent, error });
        return;
    }
    outcome.wrote |= !plan.edits.is_empty();
    state::set_wired(
        record,
        agent,
        INTEGRATION_VERSION,
        &wired,
        by,
        state::now_secs(),
    );
    if was_wired {
        outcome.refreshed.push(agent);
    } else {
        outcome.wired.push(agent);
    }
}

/// The recorded files outside this agent's current directory that still
/// hold Roost's entry. A refresh after the directory moved (a changed
/// `CODEX_HOME`, or cursor leaving `CURSOR_CONFIG_DIR` in #717) has to
/// keep naming them: the record is all [`unwire_homes`] has to find them
/// by. A file is dropped only once its entry is gone; one that cannot be
/// read is kept.
fn still_wired_elsewhere(
    home: &Home,
    agent: Agent,
    record: &Record,
    current: &[PathBuf],
) -> Vec<PathBuf> {
    let Some(entry) = state::entry(record, agent) else {
        return Vec::new();
    };
    entry
        .files
        .iter()
        .map(PathBuf::from)
        .filter(|file| !current.contains(file))
        .filter(|file| {
            let Some(dir) = crate::agent_dir_of(agent, file) else {
                return false;
            };
            if dir == home.agent_dir(agent) {
                return false;
            }
            match plan_for(agent, &home.with_agent_dir(agent, dir), Intent::Uninstall) {
                Ok(plan) => plan.skipped.is_some() || !plan.is_noop(),
                Err(_) => true,
            }
        })
        .collect()
}

/// Every place this agent's entries could be: where it lives now, plus
/// every directory the state record's file list points at.
///
/// The second half is the plan's "and from every file the state record
/// names". A `CODEX_HOME` the user has since moved away from is
/// otherwise cleaned by nothing — `off` would plan against the current
/// path, find nothing, and then delete the only record of where the old
/// install was.
pub(crate) fn unwire_homes(home: &Home, agent: Agent, record: &Record) -> Vec<Home> {
    let mut dirs = vec![home.agent_dir(agent).to_path_buf()];
    if let Some(entry) = state::entry(record, agent) {
        for file in &entry.files {
            let Some(dir) = crate::agent_dir_of(agent, std::path::Path::new(file)) else {
                continue;
            };
            if !dirs.contains(&dir) {
                dirs.push(dir);
            }
        }
    }
    dirs.into_iter()
        .map(|dir| home.with_agent_dir(agent, dir))
        .collect()
}

fn unwire_one(home: &Home, agent: Agent, guard: Guard, record: &mut Record, outcome: &mut Outcome) {
    let mut removed_anything = false;
    // The record is only forgotten when every place it named came clean.
    // Dropping it after a skip or a failure is how a half-cleaned
    // machine becomes one nothing knows how to finish.
    let mut clean = true;

    for at in unwire_homes(home, agent, record) {
        let plan = match plan_for(agent, &at, Intent::Uninstall) {
            Ok(plan) => plan,
            Err(error) => {
                outcome.errors.push(AgentError { agent, error });
                clean = false;
                continue;
            }
        };
        if let Some(reason) = plan.skipped {
            outcome.skipped.push(AgentSkip { agent, reason });
            clean = false;
            continue;
        }
        if plan.is_noop() {
            continue;
        }
        if let Err(error) = apply(&plan, guard) {
            outcome.errors.push(AgentError { agent, error });
            clean = false;
            continue;
        }
        outcome.wrote = true;
        removed_anything = true;
    }

    if clean {
        record.remove(agent.source());
    }
    if removed_anything {
        outcome.removed.push(agent);
    }
}

fn collect_warnings(agent: Agent, plan: &InstallPlan, outcome: &mut Outcome) {
    for warning in &plan.warnings {
        outcome.warnings.push(AgentWarning {
            agent,
            warning: warning.clone(),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_name_resolver_keeps_the_ones_it_cannot_resolve() {
        let (known, unknown) = resolve_names(["codex", "Cursor", "gemini", "codex"]);
        assert_eq!(known, vec![Agent::Codex, Agent::Cursor]);
        assert_eq!(unknown, vec!["gemini"]);
    }

    fn a_home(root: &std::path::Path) -> Home {
        std::fs::create_dir_all(root.join(".claude")).unwrap();
        Home::rooted(root)
    }

    fn all() -> Mode {
        Mode::Allow(ALL_AGENTS.to_vec())
    }

    fn config_text(home: &Home) -> String {
        std::fs::read_to_string(home.config_path()).unwrap_or_default()
    }

    /// `set_hooks` writes the switches and the `off` shadow and nothing
    /// else: no agent file is created, and the record is never read.
    #[test]
    fn set_hooks_writes_the_switches_and_an_off_shadow_only() {
        let dir = tempfile::tempdir().unwrap();
        let home = a_home(dir.path());
        let mode = Mode::Allow(vec![Agent::Codex, Agent::Claude]);

        assert!(set_hooks(&home, &mode, Guard::PERMITTED).expect("set"));
        let text = config_text(&home);
        assert!(
            text.contains("agent-integration = claude, codex, -grok, -opencode"),
            "{text}"
        );
        assert!(text.contains("agent-hooks = off"), "{text}");
        assert!(!dir.path().join(".claude/settings.json").exists());
        assert!(!home.record_path().exists());

        assert!(
            !set_hooks(&home, &mode, Guard::PERMITTED).expect("set again"),
            "an unchanged answer rewrote config.conf"
        );
    }

    /// A Cursor name in the mode is dropped: there is no switch for it.
    #[test]
    fn set_hooks_has_no_switch_for_a_retired_agent() {
        let dir = tempfile::tempdir().unwrap();
        let home = a_home(dir.path());
        set_hooks(
            &home,
            &Mode::Allow(vec![Agent::Claude, Agent::Cursor]),
            Guard::PERMITTED,
        )
        .expect("set");
        let text = config_text(&home);
        assert!(
            text.contains("agent-integration = claude, -codex, -grok, -opencode"),
            "{text}"
        );
        assert!(!dir.path().join(".cursor").exists());
    }

    /// A refused run and an unreadable config both fail before anything
    /// is written.
    #[test]
    fn a_set_refused_or_unreadable_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let home = a_home(dir.path());
        let fenced = Guard {
            test_mode: true,
            forced: false,
        };
        assert!(matches!(
            set_hooks(&home, &all(), fenced),
            Err(InstallError::TestModeRefused)
        ));
        assert!(!home.config_path().exists());

        std::fs::create_dir_all(home.config_path()).unwrap();
        let failed = set_hooks(&home, &all(), Guard::PERMITTED);
        assert!(matches!(failed, Err(InstallError::Io { .. })), "{failed:?}");
    }

    /// The explicit verbs leave the switches alone: an install is not a
    /// consent, and an uninstall is not a switch-off.
    #[test]
    fn install_and_uninstall_touch_no_config_key() {
        let dir = tempfile::tempdir().unwrap();
        let home = a_home(dir.path());
        roost_ui_model::config::set_key(home.config_path(), "agent-integration", "-codex").unwrap();
        let before = config_text(&home);

        install(&home, &[Agent::Claude], "local", Guard::PERMITTED).expect("install");
        assert_eq!(config_text(&home), before);
        assert!(
            std::fs::read_to_string(dir.path().join(".claude/settings.json"))
                .unwrap()
                .contains("ROOST_AGENT_HOOK")
        );

        uninstall(&home, &[Agent::Claude], Guard::PERMITTED).expect("uninstall");
        assert_eq!(config_text(&home), before);
    }

    fn claude_row(home: &Home, mode: &Mode) -> Status {
        status(home, mode)
            .expect("status")
            .into_iter()
            .find(|row| row.agent == Agent::Claude)
            .expect("claude row")
    }

    /// The record and the agent's own files are two sources, and
    /// `status` has to answer for both. Wiring the entries and then
    /// deleting `~/.config/roost/agent-hooks.json` leaves a machine that
    /// is *fully wired* — anything reading only the record calls it "not
    /// wired" and sends the user to reinstall something already there.
    #[test]
    fn a_lost_state_record_does_not_make_installed_entries_disappear() {
        let dir = tempfile::tempdir().unwrap();
        let home = a_home(dir.path());
        install(&home, &[Agent::Claude], "local", Guard::PERMITTED).expect("install");

        let wired = claude_row(&home, &all());
        assert_eq!(wired.wired, Some(crate::command::INTEGRATION_VERSION));
        assert!(wired.entries_on_disk);
        assert!(wired.up_to_date);

        std::fs::remove_file(dir.path().join(".config/roost/agent-hooks.json")).unwrap();

        let orphaned = claude_row(&home, &all());
        assert_eq!(orphaned.wired, None, "the record really is gone");
        assert!(
            orphaned.entries_on_disk,
            "the entries are still in ~/.claude/settings.json"
        );
        assert!(orphaned.up_to_date);
    }

    /// The mirror image: a record that survives the file it describes.
    /// `wired` still says v2 because that is what the record claims —
    /// `entries_on_disk` is what says the claim is empty.
    #[test]
    fn a_record_that_outlives_the_entries_reports_nothing_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let home = a_home(dir.path());
        install(&home, &[Agent::Claude], "local", Guard::PERMITTED).expect("install");
        std::fs::write(dir.path().join(".claude/settings.json"), "{}\n").unwrap();

        let row = claude_row(&home, &all());
        assert_eq!(row.wired, Some(crate::command::INTEGRATION_VERSION));
        assert!(!row.entries_on_disk, "the settings file was emptied");
        assert!(!row.up_to_date);
    }

    /// An older integration version's entry is still *wired* — it is the
    /// install plan that is non-empty, not the file. Deriving "wired"
    /// from `up_to_date` would report v1 entries as absent.
    #[test]
    fn an_older_versions_entry_still_counts_as_wired_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let home = a_home(dir.path());
        install(&home, &[Agent::Claude], "local", Guard::PERMITTED).expect("install");

        // The commands are JSON string values, so the file spells their
        // inner quotes escaped.
        let escaped = |s: &str| s.replace('"', "\\\"");
        let settings = dir.path().join(".claude/settings.json");
        let v1 = crate::command::owned_commands(Agent::Claude)
            .last()
            .unwrap()
            .clone();
        let before = std::fs::read_to_string(&settings).unwrap();
        let after = before.replace(
            &escaped(&crate::command::installed_command(Agent::Claude)),
            &escaped(&v1),
        );
        assert_ne!(before, after, "the v1 rewrite matched nothing");
        std::fs::write(&settings, after).unwrap();

        let row = claude_row(&home, &all());
        assert!(row.entries_on_disk, "a v1 entry is still an entry");
        assert!(!row.up_to_date, "but it is not current");
    }

    /// One row per adapter, retired ones last, and a retired agent is
    /// never `on` — not even when an older answer still names it.
    #[test]
    fn status_lists_every_adapter_with_cursor_last_and_off() {
        let dir = tempfile::tempdir().unwrap();
        let home = a_home(dir.path());
        std::fs::create_dir_all(dir.path().join(".cursor")).unwrap();
        roost_ui_model::config::set_key(home.config_path(), "agent-integration", "cursor").unwrap();

        let rows = status(&home, &all()).expect("status");
        let agents: Vec<Agent> = rows.iter().map(|row| row.agent).collect();
        assert_eq!(agents, every_agent().collect::<Vec<_>>());
        assert_eq!(rows.len(), 5);
        let cursor = rows.last().unwrap();
        assert_eq!(cursor.agent, Agent::Cursor);
        assert!(cursor.present);
        assert!(!cursor.on);
        assert!(rows[..4].iter().all(|row| row.on));
    }

    #[test]
    fn every_agent_resolves_by_the_name_status_prints() {
        let names: Vec<&str> = every_agent().map(|a| a.source()).collect();
        let (known, unknown) = resolve_names(names);
        assert_eq!(known, every_agent().collect::<Vec<_>>());
        assert!(unknown.is_empty());
        for agent in ALL_AGENTS {
            assert!(agent_names().contains(agent.source()), "{}", agent.source());
        }
    }

    /// The config key and the engine's mode are one decision in two
    /// spellings; `Ask` is the third state that never reaches the engine.
    #[test]
    fn a_mode_round_trips_through_the_config_key() {
        for mode in [Mode::Allow(vec![Agent::Codex, Agent::Grok]), Mode::Off] {
            assert_eq!(Mode::from_config(&mode.to_config()), Some(mode));
        }
        assert_eq!(Mode::from_config(&AgentHooks::Ask), None);
        // A name from a newer Roost allows nothing here — this build has
        // no file to write for it — but it stays in the key it came from.
        assert_eq!(
            Mode::from_config(&AgentHooks::Allow {
                agents: vec!["codex".into()],
                unknown: vec!["gemini".into()],
            }),
            Some(Mode::Allow(vec![Agent::Codex]))
        );
    }
}
