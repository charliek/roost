//! Where each agent keeps its configuration.
//!
//! Every path this crate touches is derived from one [`Home`], and a
//! `Home` is built either from the environment or from an explicit
//! root. That is not a testing convenience — it is the harness jail:
//! a test that constructs `Home::rooted(tempdir)` cannot reach a real
//! dotfile even if every other guard failed.

use std::path::{Path, PathBuf};

use roost_agent::Agent;
use roost_ui_model::config::ConfigLock;

use crate::error::InstallError;
use crate::skill_files::SKILL_NAME;

/// The environment variable that relocates `agent`'s config directory,
/// as that agent itself documents it. Cursor has none for hooks:
/// cursor-agent 2026.11.05 reads user hooks only from
/// `$HOME/.cursor/hooks.json`, whatever `CURSOR_CONFIG_DIR` says (#717).
pub const fn config_dir_env(agent: Agent) -> Option<&'static str> {
    match agent {
        Agent::Claude => Some("CLAUDE_CONFIG_DIR"),
        Agent::Codex => Some("CODEX_HOME"),
        Agent::Grok => Some("GROK_HOME"),
        Agent::Cursor => None,
        Agent::Opencode => Some("OPENCODE_CONFIG_DIR"),
    }
}

/// The default location of `agent`'s config directory, relative to the
/// user's home.
const fn default_config_dir(agent: Agent) -> &'static str {
    match agent {
        Agent::Claude => ".claude",
        Agent::Codex => ".codex",
        Agent::Grok => ".grok",
        Agent::Cursor => ".cursor",
        Agent::Opencode => ".config/opencode",
    }
}

/// The resolved config directory of every supported agent, plus Roost's
/// own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Home {
    home: PathBuf,
    config: PathBuf,
    claude: PathBuf,
    codex: PathBuf,
    grok: PathBuf,
    cursor: PathBuf,
    opencode: PathBuf,
}

impl Home {
    /// Resolve against `home`, letting `env` relocate any agent.
    ///
    /// `env` is a parameter rather than a `std::env::var` call so the
    /// override behaviour is testable without mutating process-global
    /// state from parallel test threads.
    pub fn resolve(home: impl Into<PathBuf>, env: impl Fn(&str) -> Option<String>) -> Home {
        let home = home.into();
        let dir = |agent: Agent| -> PathBuf {
            match config_dir_env(agent)
                .and_then(&env)
                .filter(|v| !v.trim().is_empty())
            {
                Some(value) => {
                    let path = PathBuf::from(value);
                    if path.is_absolute() {
                        path
                    } else {
                        home.join(path)
                    }
                }
                None => home.join(default_config_dir(agent)),
            }
        };
        Home {
            claude: dir(Agent::Claude),
            codex: dir(Agent::Codex),
            grok: dir(Agent::Grok),
            cursor: dir(Agent::Cursor),
            opencode: dir(Agent::Opencode),
            config: roost_ui_model::config::config_path_in(
                &home,
                env("ROOST_CONFIG").as_deref().map(std::ffi::OsStr::new),
            ),
            home,
        }
    }

    /// The real user's layout: `$HOME` plus whatever the environment
    /// says about each agent.
    pub fn from_env() -> Result<Home, InstallError> {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .filter(|p| !p.as_os_str().is_empty())
            .ok_or(InstallError::NoHome)?;
        let mut resolved = Home::resolve(home, |key| std::env::var(key).ok());
        // `ROOST_CONFIG` is re-read as an `OsString` because that is how
        // the UI reads it, and a path is not required to be UTF-8. The
        // `env` closure above hands back `String`s — right for the agent
        // directories, whose overrides are trimmed as text — and a
        // non-UTF-8 override taken through it would vanish, leaving this
        // process writing the default config while the UI read the
        // override. One file, two names, is the one failure this key
        // must not have.
        resolved.config = roost_ui_model::config::config_path_in(
            &resolved.home,
            std::env::var_os("ROOST_CONFIG").as_deref(),
        );
        Ok(resolved)
    }

    /// Defaults only, under `root`. The environment is ignored, which is
    /// exactly what a test wants.
    pub fn rooted(root: impl Into<PathBuf>) -> Home {
        Home::resolve(root, |_| None)
    }

    pub fn path(&self) -> &Path {
        &self.home
    }

    /// The same home with one agent's directory pointed somewhere else.
    ///
    /// What `agent-hooks = off` needs: the state record can name a
    /// `CODEX_HOME` the user has since moved away from, and the plan
    /// pins that `off` cleans *those* files too rather than orphaning
    /// them. Roost's own paths — the record, the lock — stay put.
    pub fn with_agent_dir(&self, agent: Agent, dir: impl Into<PathBuf>) -> Home {
        let dir = dir.into();
        let mut out = self.clone();
        match agent {
            Agent::Claude => out.claude = dir,
            Agent::Codex => out.codex = dir,
            Agent::Grok => out.grok = dir,
            Agent::Cursor => out.cursor = dir,
            Agent::Opencode => out.opencode = dir,
        }
        out
    }

    pub fn agent_dir(&self, agent: Agent) -> &Path {
        match agent {
            Agent::Claude => &self.claude,
            Agent::Codex => &self.codex,
            Agent::Grok => &self.grok,
            Agent::Cursor => &self.cursor,
            Agent::Opencode => &self.opencode,
        }
    }

    /// The config directory normally signals presence. `roostctl skill
    /// install` can create it solely to link the skill for Claude Code.
    pub fn is_present(&self, agent: Agent) -> bool {
        let dir = self.agent_dir(agent);
        dir.is_dir() && !(agent == Agent::Claude && self.claude_has_only_skill_link())
    }

    fn claude_has_only_skill_link(&self) -> bool {
        fn only_entry(dir: &Path, name: &str) -> bool {
            let Ok(mut entries) = dir.read_dir() else {
                return false;
            };
            matches!(entries.next(), Some(Ok(entry)) if entry.file_name() == name)
                && entries.next().is_none()
        }

        let skills = self.claude.join("skills");
        let link = skills.join(SKILL_NAME);
        let skill = self.home.join(".agents/skills").join(SKILL_NAME);
        only_entry(&self.claude, "skills")
            && only_entry(&skills, SKILL_NAME)
            && link.is_symlink()
            && matches!((link.canonicalize(), skill.canonicalize()), (Ok(a), Ok(b)) if a == b)
    }

    /// Roost's own configuration directory — where the state record
    /// lives.
    pub fn roost_config_dir(&self) -> PathBuf {
        self.home.join(".config/roost")
    }

    /// `<config dir>/roost/agent-hooks.json`.
    pub fn record_path(&self) -> PathBuf {
        self.roost_config_dir().join("agent-hooks.json")
    }

    /// `config.conf` — the file carrying the `agent-hooks` key this
    /// crate writes, resolved at construction by
    /// [`roost_ui_model::config::config_path_in`] *against this `Home`*,
    /// so a [`Home::rooted`] jail cannot reach the developer's real
    /// config however the process environment is set.
    pub fn config_path(&self) -> &Path {
        &self.config
    }

    /// The lock every writer in this crate runs under — one per
    /// [`Home::config_path`], because the `agent-hooks` key and the
    /// agent files it authorises have to move together.
    ///
    /// Named here rather than spelled out at each entry point so there
    /// is one answer to "which file do Roost's writers contend on", and
    /// so a `Home` built for a jail locks inside that jail.
    pub fn config_lock(&self) -> Result<ConfigLock, InstallError> {
        Ok(ConfigLock::acquire(self.config_path())?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use roost_agent::every_agent;
    use std::collections::HashMap;

    fn env_of(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect()
    }

    #[test]
    fn defaults_sit_where_each_agent_documents_them() {
        let home = Home::rooted("/home/u");
        assert_eq!(home.agent_dir(Agent::Claude), Path::new("/home/u/.claude"));
        assert_eq!(home.agent_dir(Agent::Codex), Path::new("/home/u/.codex"));
        assert_eq!(home.agent_dir(Agent::Grok), Path::new("/home/u/.grok"));
        assert_eq!(home.agent_dir(Agent::Cursor), Path::new("/home/u/.cursor"));
        assert_eq!(
            home.agent_dir(Agent::Opencode),
            Path::new("/home/u/.config/opencode")
        );
        assert_eq!(
            home.record_path(),
            Path::new("/home/u/.config/roost/agent-hooks.json")
        );
    }

    /// Each agent's own override wins. This is the jail the e2e harness
    /// relies on: point `HOME` and the four overrides somewhere else and
    /// nothing real is reachable.
    #[test]
    fn every_agent_but_cursor_has_an_env_override() {
        let env = env_of(&[
            ("CLAUDE_CONFIG_DIR", "/jail/claude"),
            ("CODEX_HOME", "/jail/codex"),
            ("GROK_HOME", "/jail/grok"),
            ("CURSOR_CONFIG_DIR", "/jail/cursor"),
            ("OPENCODE_CONFIG_DIR", "/jail/opencode"),
        ]);
        let home = Home::resolve("/home/u", |k| env.get(k).cloned());
        for agent in every_agent() {
            let expected = match agent {
                Agent::Cursor => "/home/u/.cursor".to_owned(),
                _ => format!("/jail/{}", agent.source()),
            };
            assert_eq!(
                home.agent_dir(agent),
                Path::new(&expected),
                "{}",
                agent.source()
            );
        }
    }

    #[test]
    fn a_relative_override_is_taken_against_home() {
        let env = env_of(&[("CODEX_HOME", "dotfiles/codex")]);
        let home = Home::resolve("/home/u", |k| env.get(k).cloned());
        assert_eq!(
            home.agent_dir(Agent::Codex),
            Path::new("/home/u/dotfiles/codex")
        );
    }

    #[test]
    fn a_blank_override_is_not_an_override() {
        let env = env_of(&[("CLAUDE_CONFIG_DIR", "   ")]);
        let home = Home::resolve("/home/u", |k| env.get(k).cloned());
        assert_eq!(home.agent_dir(Agent::Claude), Path::new("/home/u/.claude"));
    }

    /// The jail covers `config.conf` too. Every acceptance test and the
    /// e2e harness build a `Home::rooted(tempdir)`, and this crate now
    /// *writes* the `agent-hooks` key — a resolution that consulted the
    /// process environment would put that write in the developer's real
    /// config.
    #[test]
    fn a_rooted_home_keeps_its_config_inside_the_jail() {
        // Set on the process, which is the whole assertion: `rooted`
        // resolves through its own `|_| None` closure, so what the
        // developer running the suite has exported cannot reach it.
        std::env::set_var("ROOST_CONFIG", "/etc/roost/config.conf");
        let home = Home::rooted("/jail");
        std::env::remove_var("ROOST_CONFIG");

        assert_eq!(
            home.config_path(),
            Path::new("/jail/.config/roost/config.conf")
        );
    }

    /// …and the real user's layout does honour it, which is what the E2E
    /// harness's seeded config depends on.
    #[test]
    fn an_explicit_override_moves_the_config_path() {
        let env = env_of(&[("ROOST_CONFIG", "/jail/config.conf")]);
        let home = Home::resolve("/home/u", |k| env.get(k).cloned());
        assert_eq!(home.config_path(), Path::new("/jail/config.conf"));
    }

    #[test]
    fn an_empty_agent_directory_counts_as_present() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home::rooted(dir.path());
        assert!(!home.is_present(Agent::Claude));
        std::fs::create_dir_all(home.agent_dir(Agent::Claude)).unwrap();
        assert!(home.is_present(Agent::Claude));
    }

    #[test]
    fn only_the_roost_link_is_ignored_in_a_relocated_claude_directory() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let home =
            Home::rooted(dir.path()).with_agent_dir(Agent::Claude, dir.path().join("custom"));
        let skills = home.agent_dir(Agent::Claude).join("skills");
        let canonical = dir.path().join(".agents/skills/roost");
        std::fs::create_dir_all(&skills).unwrap();
        std::fs::create_dir_all(&canonical).unwrap();
        let link = skills.join("roost");
        symlink(&canonical, &link).unwrap();
        assert!(!home.is_present(Agent::Claude));

        std::fs::create_dir(skills.join("other")).unwrap();
        assert!(home.is_present(Agent::Claude));
        std::fs::remove_dir(skills.join("other")).unwrap();
        std::fs::remove_file(&link).unwrap();
        symlink(dir.path(), &link).unwrap();
        assert!(home.is_present(Agent::Claude));
    }
}
