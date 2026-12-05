//! The end-to-end cases, driven against committed fixture home trees.
//!
//! Every fixture under `tests/fixtures/homes/` is copied into a tempdir
//! before anything is applied, so no test can write into the source
//! tree — and no test goes anywhere near a real dotfile, because a
//! [`Home`] is always rooted at that tempdir.
//!
//! The fixtures are the shapes the real files have: a `settings.json`
//! with a `permissions` block and herdr's hook groups already in it, a
//! comment-bearing `config.toml` carrying somebody else's `[hooks.state]`
//! entry, cursor's flat file with a foreign `afterAgentResponse` group,
//! a `settings.json` that is a symlink into a dotfile repo, and files
//! that do not parse or do not have the shape the agent documents.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use roost_agent::{every_agent, Agent};
use tempfile::TempDir;

use crate::codex_hash::{self, Handler};
use crate::command::{
    installed_command, is_roost_command, looks_edited, owned_commands, HOOK_TIMEOUT_SECS,
    INTEGRATION_VERSION,
};
use crate::error::SkipReason;
use crate::home::Home;
use crate::json::{Json, Style};
use crate::plan::Guard;
use crate::{claude, codex, cursor, ensure, grok, opencode, state};

fn fixture_root(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/homes")
        .join(name)
}

/// Copy a fixture home into a tempdir, symlinks and all.
///
/// `fs::copy` would follow a symlink and land a regular file where the
/// link was, which is precisely the bug the symlink case exists to catch.
fn copy_tree(src: &Path, dst: &Path) {
    std::fs::create_dir_all(dst).unwrap();
    for entry in std::fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let kind = entry.file_type().unwrap();
        let to = dst.join(entry.file_name());
        if kind.is_symlink() {
            std::os::unix::fs::symlink(std::fs::read_link(entry.path()).unwrap(), &to).unwrap();
        } else if kind.is_dir() {
            copy_tree(&entry.path(), &to);
        } else {
            std::fs::copy(entry.path(), &to).unwrap();
        }
    }
}

fn fixture(name: &str) -> (TempDir, Home) {
    let dir = tempfile::tempdir().unwrap();
    copy_tree(&fixture_root(name), dir.path());
    let home = Home::rooted(dir.path());
    (dir, home)
}

/// Every regular file under `root`, by path relative to it. Symlinks are
/// recorded by their target so a replaced link is a visible difference.
fn snapshot(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            let rel = path.strip_prefix(root).unwrap().to_path_buf();
            let kind = entry.file_type().unwrap();
            if kind.is_symlink() {
                let target = std::fs::read_link(&path).unwrap();
                out.insert(rel, format!("symlink -> {}", target.display()).into_bytes());
            } else if kind.is_dir() {
                walk(root, &path, out);
            } else {
                out.insert(rel, std::fs::read(&path).unwrap());
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}

fn parse_file(path: &Path) -> Json {
    Json::parse(&std::fs::read(path).unwrap()).unwrap()
}

/// Every object anywhere in a JSON document that carries a string
/// `command` — i.e. every hook handler, whatever shape the agent's file
/// uses (Claude's grouped, cursor's flat, grok's whole-file).
fn handlers(value: &Json, out: &mut Vec<Json>) {
    match value {
        Json::Object(entries) => {
            if entries
                .iter()
                .any(|(key, child)| key == "command" && child.as_str().is_some())
            {
                out.push(value.clone());
            } else {
                for (_, child) in entries {
                    handlers(child, out);
                }
            }
        }
        Json::Array(items) => items.iter().for_each(|item| handlers(item, out)),
        _ => {}
    }
}

/// The `command` strings of every handler in `agent`'s JSON files,
/// split into Roost's and everybody else's.
fn commands_on_disk(home: &Home, agent: Agent) -> (Vec<String>, Vec<String>) {
    let mut ours = Vec::new();
    let mut theirs = Vec::new();
    for file in crate::owned_files(home, agent) {
        if file.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let mut found = Vec::new();
        handlers(&parse_file(&file), &mut found);
        for handler in found {
            let command = handler
                .get("command")
                .unwrap()
                .as_str()
                .unwrap()
                .to_string();
            if is_roost_command(agent, &command) {
                ours.push(command);
            } else {
                theirs.push(command);
            }
        }
    }
    (ours, theirs)
}

fn keys(value: &Json) -> Vec<String> {
    value
        .as_object()
        .map(|entries| entries.iter().map(|(k, _)| k.clone()).collect())
        .unwrap_or_default()
}

/// Every agent with a writer, the retired ones included: what these
/// cases install, uninstall and retire.
const EVERY: [Agent; 5] = [
    Agent::Claude,
    Agent::Codex,
    Agent::Grok,
    Agent::Opencode,
    Agent::Cursor,
];

#[test]
fn every_is_every_adapter_in_order() {
    assert_eq!(EVERY.to_vec(), every_agent().collect::<Vec<_>>());
}

fn all() -> ensure::Mode {
    allow(&EVERY)
}

fn allow(agents: &[Agent]) -> ensure::Mode {
    ensure::Mode::Allow(agents.to_vec())
}

fn others(agent: Agent) -> Vec<Agent> {
    EVERY.into_iter().filter(|a| *a != agent).collect()
}

/// `installed_command` as a JSON string value spells it: the commands
/// carry quotes, and the files carry them escaped.
fn escaped(s: &str) -> String {
    s.replace('"', "\\\"")
}

fn wire_all(home: &Home) -> ensure::Outcome {
    let outcome = ensure::install(home, &EVERY, "local", Guard::PERMITTED).unwrap();
    assert!(outcome.is_clean(), "{:?}", outcome.errors);
    outcome
}

/// The `agent-hooks` line this home's `config.conf` now carries, or `""`.
fn hooks_key(home: &Home) -> String {
    std::fs::read_to_string(home.config_path())
        .unwrap_or_default()
        .lines()
        .filter(|line| line.trim_start().starts_with("agent-hooks"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// A guard on the fixtures themselves: the byte-restore claim below only
/// means something if the printer reproduces these files exactly, so a
/// fixture that drifts out of canonical layout fails here with a clear
/// reason rather than as a confusing diff later.
#[test]
fn the_json_fixtures_are_in_the_layout_the_printer_writes() {
    for (name, rel) in [
        ("all", ".claude/settings.json"),
        ("all", ".codex/hooks.json"),
        ("all", ".cursor/hooks.json"),
        ("all", ".grok/settings.json"),
        ("foreign", ".claude/settings.json"),
        ("symlinked", "dotfiles/claude-settings.json"),
    ] {
        let path = fixture_root(name).join(rel);
        let text = std::fs::read_to_string(&path).unwrap();
        let rendered = Json::parse(text.as_bytes())
            .unwrap()
            .render(&Style::detect(&text));
        assert_eq!(rendered, text, "{name}/{rel} is not canonically laid out");
    }
}

/// herdr's `trusted_hash`, as the `all` fixture's `config.toml` spells
/// it.
fn fixture_trusted_hash() -> String {
    std::fs::read_to_string(fixture_root("all").join(".codex/config.toml"))
        .unwrap()
        .lines()
        .find_map(|line| {
            line.trim()
                .strip_prefix("trusted_hash = ")
                .map(|value| value.trim_matches('"').to_string())
        })
        .expect("the fixture carries herdr's trust entry")
}

/// The same guard, for the one fixture value nothing at runtime can
/// check: the `all` home's `[hooks.state]` entry has to be the hash
/// codex would compute for the handler in that home's own
/// `hooks.json`.
///
/// Nothing compares them during a test — the tree is copied into a
/// tempdir, so the key's `/home/fixture` path never matches the
/// `key_source` the code derives — which is exactly why a wrong value
/// can sit here indefinitely while the fixture claims to be a machine
/// whose other tool is already trusted.
#[test]
fn the_codex_fixture_trusts_its_own_handler() {
    let root = fixture_root("all");
    let hooks = parse_file(&root.join(".codex/hooks.json"));
    let entry = hooks
        .get("hooks")
        .and_then(|h| h.get("SessionStart"))
        .and_then(Json::as_array)
        .and_then(|groups| groups.first())
        .and_then(|group| group.get("hooks"))
        .and_then(Json::as_array)
        .and_then(|handlers| handlers.first())
        .expect("the fixture has one SessionStart handler");

    let handler = crate::codex_hash::Handler {
        command: entry
            .get("command")
            .and_then(Json::as_str)
            .unwrap()
            .to_string(),
        timeout_sec: match entry.get("timeout") {
            Some(Json::Number(n)) => n.as_str().parse().ok(),
            _ => None,
        },
        is_async: matches!(entry.get("async"), Some(Json::Bool(true))),
        status_message: None,
        additional_context_limit: None,
    };
    let expected = crate::codex_hash::trusted_hash("SessionStart", None, &handler).unwrap();

    let config = std::fs::read_to_string(root.join(".codex/config.toml")).unwrap();
    assert_eq!(
        fixture_trusted_hash(),
        expected,
        "the fixture's trusted_hash is not the one codex would compute for the \
         handler in its own hooks.json (want {expected}):\n{config}"
    );
}

#[test]
fn ensure_wires_every_present_agent_and_says_which_were_new() {
    let (dir, home) = fixture("all");
    let outcome = wire_all(&home);

    let mut wired = outcome.wired.clone();
    wired.sort_by_key(|a| a.source());
    let mut expected = EVERY.to_vec();
    expected.sort_by_key(|a| a.source());
    assert_eq!(wired, expected, "{outcome:?}");
    assert!(outcome.skipped.is_empty(), "{:?}", outcome.skipped);

    // Every agent's file now names Roost's command, and nothing else on
    // the machine got a file it did not ask for.
    for agent in EVERY {
        let file = crate::owned_files(&home, agent)[0].clone();
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(
            text.contains("ROOST_AGENT_HOOK"),
            "{}: {text}",
            file.display()
        );
    }

    // And what landed is the exact string, not something like it —
    // ownership is byte equality, so a command that merely resembles
    // this one could never be found again.
    let written = parse_file(&claude::settings_path(&home))
        .get("hooks")
        .unwrap()
        .get("Stop")
        .unwrap()
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|group| {
            group
                .get("hooks")?
                .as_array()?
                .first()?
                .get("command")?
                .as_str()
        })
        .map(str::to_string)
        .collect::<Vec<_>>();
    assert_eq!(
        written,
        vec![
            "bash '/home/fixture/.claude/hooks/herdr-agent-state.sh' stop".to_string(),
            installed_command(Agent::Claude),
        ],
        "herdr's entry moved, or ours is not the exact string"
    );
    drop(dir);
}

/// Every `command` string that lands **on disk** resolves for an agent
/// that interpolates before executing.
///
/// The constant is fenced in `command.rs`, but the constant is not what
/// grok reads — the file is, and each agent's file is composed by a
/// different writer: claude and cursor merge into the user's document,
/// codex merges a grouped one and then hashes it, and grok renders a
/// whole file it owns. A fix applied to the constant while one of those
/// writers kept composing its own variant would put the red rows
/// straight back, and only this test would notice.
///
/// opencode is the deliberate exception: its plugin is JavaScript that
/// reads `process.env` and spawns, so there is no command string to
/// check — the assertion for it is that it has none.
#[test]
fn no_agents_file_carries_a_reference_an_agent_cannot_resolve() {
    let (dir, home) = fixture("all");
    wire_all(&home);

    for agent in EVERY.iter().filter(|a| **a != Agent::Opencode) {
        // codex's second file is `config.toml`, which carries hashes
        // rather than commands; `commands_on_disk` reads only the JSON.
        let (ours, _) = commands_on_disk(&home, *agent);
        for command in &ours {
            assert!(
                crate::command::every_reference_has_a_default(command),
                "{}: carries a bare reference: {command}",
                agent.source(),
            );
        }
        // Vacuity guard: a walk that matched nothing would pass above
        // for every agent, including one whose writer had broken.
        assert!(
            !ours.is_empty(),
            "{}: no Roost command found",
            agent.source()
        );
    }

    // opencode's exemption is checked, not assumed: the plugin spawns
    // the hook itself, so the moment its file grows a shell command it
    // belongs in the loop above instead.
    let plugin = std::fs::read_to_string(&crate::owned_files(&home, Agent::Opencode)[0]).unwrap();
    assert!(plugin.contains("process.env"), "{plugin}");
    assert!(!plugin.contains("sh -c"), "opencode grew a shell command");
    drop(dir);
}

/// The upgrade path, end to end. A machine wired by the previous
/// release looks like this right now: the previous command spelling in
/// four JSON files, the previous hashes and the uniform timeout on
/// codex's side, the previous version in the plugin header and in the
/// state record. A plain `ensure` — the one the UIs run at startup —
/// has to bring all of it to the current version, for every agent,
/// without duplicating an entry, touching a foreign one, or leaving a
/// stale trust hash behind for codex to put a dialog on. That is the
/// only way a fix like v3's ever reaches a user.
///
/// Written against "the previous version", not "v2", so the next bump
/// keeps it honest without an edit; the rewind asserts it matched
/// something in every file, so a bump that forgets to keep the old
/// spelling in `owned_commands` fails here rather than orphaning
/// entries in the field.
#[test]
fn ensure_refreshes_an_install_left_by_the_previous_version() {
    let (dir, home) = fixture("all");
    wire_all(&home);
    let previous_version = INTEGRATION_VERSION - 1;
    let hash = |command: &str, event: &str| {
        let timeout = codex_hash::normalize_timeout(event, Some(HOOK_TIMEOUT_SECS));
        codex_hash::trusted_hash(event, None, &Handler::roost(command, timeout)).unwrap()
    };
    let per_agent = |home: &Home| -> Vec<(Agent, Vec<String>, Vec<String>)> {
        EVERY
            .iter()
            .filter(|a| **a != Agent::Opencode)
            .map(|a| {
                let (ours, theirs) = commands_on_disk(home, *a);
                (*a, ours, theirs)
            })
            .collect()
    };
    let fresh = per_agent(&home);

    // Rewind every file to what the previous release wrote.
    for agent in EVERY {
        let now = installed_command(agent);
        let then = owned_commands(agent)[1].clone();
        for file in crate::owned_files(&home, agent) {
            let text = std::fs::read_to_string(&file).unwrap();
            let rewound = match (agent, file.extension().and_then(|e| e.to_str())) {
                (Agent::Opencode, _) => text.replacen(
                    &format!("integration version {INTEGRATION_VERSION}"),
                    &format!("integration version {previous_version}"),
                    1,
                ),
                (Agent::Codex, Some("toml")) => roost_agent::codex::CODEX_HOOK_EVENTS
                    .iter()
                    .fold(text.clone(), |t, event| {
                        t.replace(&hash(&now, event), &hash(&then, event))
                    }),
                (Agent::Codex, _) => {
                    // The previous release also wrote the uniform
                    // timeout — the one codex clamps and warns about.
                    let mut doc = Json::parse(text.as_bytes()).unwrap();
                    set_roost_timeouts(&mut doc, agent, HOOK_TIMEOUT_SECS);
                    doc.render(&Style::detect(&text))
                        .replace(&escaped(&now), &escaped(&then))
                }
                _ => text.replace(&escaped(&now), &escaped(&then)),
            };
            assert_ne!(
                rewound,
                text,
                "{}: the rewind matched nothing in {}",
                agent.source(),
                file.display()
            );
            std::fs::write(&file, rewound).unwrap();
        }
    }
    let (mut record, _) = state::load(&home).unwrap();
    for entry in record.values_mut() {
        entry.integration_version = previous_version;
    }
    state::save(&home, &record).unwrap();

    // The rewind is what an out-of-date machine looks like: wired, on
    // disk, not current — the row `roostctl agent status` prints as
    // "wired@vN, out of date".
    for row in ensure::status(&home, &all()).unwrap() {
        assert_eq!(row.wired, Some(previous_version), "{}", row.agent.source());
        assert!(row.entries_on_disk, "{}", row.agent.source());
        assert!(!row.up_to_date, "{}", row.agent.source());
    }

    let outcome = wire_all(&home);
    let mut refreshed: Vec<&str> = outcome.refreshed.iter().map(|a| a.source()).collect();
    refreshed.sort_unstable();
    let mut every: Vec<&str> = EVERY.iter().map(|a| a.source()).collect();
    every.sort_unstable();
    assert_eq!(
        refreshed, every,
        "every agent is refreshed, none wired anew"
    );
    assert!(outcome.wired.is_empty(), "{:?}", outcome.wired);

    // Every file carries the current spelling exactly as many times as
    // a fresh install writes it — no stale copy, no duplicate — and the
    // foreign entries are untouched.
    for ((agent, ours, theirs), (_, fresh_ours, fresh_theirs)) in
        per_agent(&home).iter().zip(fresh.iter())
    {
        let name = agent.source();
        assert_eq!(ours.len(), fresh_ours.len(), "{name}: entry count moved");
        for command in ours {
            assert_eq!(command, &installed_command(*agent), "{name}");
        }
        assert_eq!(theirs, fresh_theirs, "{name}: a foreign entry changed");
    }

    // codex: the current hashes are in, the previous ones are gone,
    // herdr's is still there, and the two capped events carry the cap.
    let config = std::fs::read_to_string(codex::config_path(&home)).unwrap();
    let now = installed_command(Agent::Codex);
    let then = owned_commands(Agent::Codex)[1].clone();
    for event in roost_agent::codex::CODEX_HOOK_EVENTS {
        assert!(
            config.contains(&hash(&now, event)),
            "{event}: current hash missing"
        );
        assert!(
            !config.contains(&hash(&then, event)),
            "{event}: stale hash kept"
        );
    }
    assert!(config.contains(&fixture_trusted_hash()));
    let hooks = parse_file(&codex::hooks_path(&home))
        .get("hooks")
        .cloned()
        .unwrap();
    for (event, expected) in [
        ("SessionEnd", 3u64),
        ("Interrupt", 3),
        ("Stop", HOOK_TIMEOUT_SECS),
    ] {
        let mut found = Vec::new();
        handlers(hooks.get(event).unwrap(), &mut found);
        let ours: Vec<&Json> = found
            .iter()
            .filter(|h| is_roost_command(Agent::Codex, h.get("command").unwrap().as_str().unwrap()))
            .collect();
        assert_eq!(ours.len(), 1, "{event}");
        assert_eq!(
            ours[0].get("timeout"),
            Some(&Json::Number(expected.into())),
            "{event}"
        );
    }

    // opencode's header and the record both say current.
    let plugin = std::fs::read_to_string(opencode::plugin_path(&home)).unwrap();
    assert!(
        plugin
            .lines()
            .next()
            .unwrap()
            .ends_with(&format!("integration version {INTEGRATION_VERSION}")),
        "{plugin}"
    );
    let (record, _) = state::load(&home).unwrap();
    for agent in EVERY {
        assert_eq!(
            state::entry(&record, agent).unwrap().integration_version,
            INTEGRATION_VERSION,
            "{}",
            agent.source()
        );
    }

    // And it is done: a second ensure has nothing left to write.
    for agent in EVERY {
        let plan = ensure::plan(agent, &home, &all()).unwrap();
        assert!(plan.is_noop(), "{} would edit again", agent.source());
    }
    drop(dir);
}

/// Set the `timeout` of every Roost handler in `value` — the rewind's
/// way of writing what the previous release wrote.
fn set_roost_timeouts(value: &mut Json, agent: Agent, timeout: u64) {
    match value {
        Json::Object(entries) => {
            let ours = entries.iter().any(|(key, child)| {
                key == "command" && child.as_str().is_some_and(|c| is_roost_command(agent, c))
            });
            if ours {
                if let Some((_, slot)) = entries.iter_mut().find(|(key, _)| key == "timeout") {
                    *slot = Json::Number(timeout.into());
                }
            } else {
                for (_, child) in entries.iter_mut() {
                    set_roost_timeouts(child, agent, timeout);
                }
            }
        }
        Json::Array(items) => items
            .iter_mut()
            .for_each(|item| set_roost_timeouts(item, agent, timeout)),
        _ => {}
    }
}

/// W3's first half: on a home with all five agents present, an install
/// adds Roost's entries and changes nothing else. Comments, key order,
/// foreign hooks and unrelated settings all survive.
#[test]
fn an_install_adds_only_roosts_entries() {
    let (_dir, home) = fixture("all");
    let before_claude = parse_file(&claude::settings_path(&home));
    let before_cursor = parse_file(&cursor::hooks_path(&home));
    let before_codex_toml = std::fs::read_to_string(codex::config_path(&home)).unwrap();

    wire_all(&home);

    // Claude: the top-level key order is untouched, every unrelated
    // value is identical, and herdr's group is still first and still
    // carries its matcher.
    let after = parse_file(&claude::settings_path(&home));
    assert_eq!(keys(&after), keys(&before_claude));
    for key in [
        "permissions",
        "model",
        "statusLine",
        "enabledPlugins",
        "tui",
    ] {
        assert_eq!(after.get(key), before_claude.get(key), "{key} changed");
    }
    let herdr = &after
        .get("hooks")
        .unwrap()
        .get("SessionStart")
        .unwrap()
        .as_array()
        .unwrap()[0];
    assert_eq!(
        herdr,
        &before_claude
            .get("hooks")
            .unwrap()
            .get("SessionStart")
            .unwrap()
            .as_array()
            .unwrap()[0]
    );
    assert_eq!(herdr.get("matcher").unwrap().as_str(), Some("*"));

    // Cursor: the foreign groups keep their contents and their order,
    // and `version` is still the user's.
    let after = parse_file(&cursor::hooks_path(&home));
    assert_eq!(keys(&after), keys(&before_cursor));
    assert_eq!(after.get("version"), before_cursor.get("version"));
    let foreign = before_cursor
        .get("hooks")
        .unwrap()
        .get("beforeShellExecution")
        .unwrap();
    assert_eq!(
        after
            .get("hooks")
            .unwrap()
            .get("beforeShellExecution")
            .unwrap()
            .as_array()
            .unwrap()[0],
        foreign.as_array().unwrap()[0]
    );

    // codex: comments and unrelated tables come through `toml_edit`
    // untouched, and somebody else's trust entry is still there. The
    // hash is read out of the fixture rather than copied here: a second
    // literal is a second thing to keep in step with the fixture's own
    // `hooks.json`, and that is precisely how the fixture's value came
    // to be a hash of a command it does not contain.
    let foreign_trust = fixture_trusted_hash();
    let after = std::fs::read_to_string(codex::config_path(&home)).unwrap();
    for kept in [
        "# Hand-edited, comment-bearing, and none of Roost's business.",
        "# herdr turned this on; Roost must leave it on when it unwires.",
        "js_repl = false",
        foreign_trust.as_str(),
        "[projects.\"/private/tmp\"]",
    ] {
        assert!(after.contains(kept), "lost from config.toml: {kept}");
    }
    assert!(
        after.starts_with(before_codex_toml.split("[hooks.state").next().unwrap()),
        "the untouched prefix of config.toml moved:\n{after}"
    );
}

/// W3's second half. The claim this proves is narrower than "every
/// foreign byte comes back", because that is not what the crate
/// promises: these fixtures are **already in the printer's layout** —
/// `the_json_fixtures_are_in_the_layout_the_printer_writes` is the guard
/// that keeps them that way — and for such a file the semantic
/// guarantee happens to be a byte guarantee. A file that is *not* in
/// that layout is covered by
/// `a_non_canonical_file_is_restored_semantically_and_keeps_its_line_endings`,
/// which is honest about the reformatting an install does once and an
/// uninstall cannot undo.
#[test]
fn an_uninstall_puts_a_canonically_laid_out_file_back_byte_for_byte() {
    let (dir, home) = fixture("all");
    let before = snapshot(dir.path());

    wire_all(&home);
    assert_ne!(snapshot(dir.path()), before, "the install changed nothing");

    let outcome = ensure::uninstall(&home, &EVERY, Guard::PERMITTED).unwrap();
    assert!(outcome.is_clean(), "{:?}", outcome.errors);

    let after = snapshot(dir.path());
    // Roost's own record and lock are new files of Roost's, not the
    // user's; everything else must be exactly as it was.
    let restored: BTreeMap<_, _> = after
        .into_iter()
        .filter(|(path, _)| !path.starts_with(".config/roost"))
        .collect();
    for (path, bytes) in &before {
        assert_eq!(
            restored
                .get(path)
                .map(|bytes| String::from_utf8_lossy(bytes)),
            Some(String::from_utf8_lossy(bytes)),
            "{} was not restored",
            path.display()
        );
    }
    let extra: Vec<_> = restored
        .keys()
        .filter(|p| !before.contains_key(*p))
        .collect();
    assert!(extra.is_empty(), "left behind: {extra:?}");
}

/// Only a file Roost *created* may be removed. One the user already had
/// — even an empty one, even a `{}` — is theirs, and an uninstall that
/// deletes it has taken something Roost never gave.
#[test]
fn an_uninstall_never_deletes_a_file_that_was_already_there() {
    for existing in ["", "{}", "{\n}\n", r#"{"hooks":{}}"#] {
        let dir = tempfile::tempdir().unwrap();
        let home = Home::rooted(dir.path());
        std::fs::create_dir_all(home.agent_dir(Agent::Cursor)).unwrap();
        let path = cursor::hooks_path(&home);
        std::fs::write(&path, existing).unwrap();

        ensure::install(&home, &[Agent::Cursor], "local", Guard::PERMITTED).unwrap();
        ensure::uninstall(&home, &[Agent::Cursor], Guard::PERMITTED).unwrap();

        assert!(
            path.exists(),
            "a file the user already had ({existing:?}) was deleted"
        );
    }
}

/// An uninstall cleans "every file the state record names", which is what
/// makes a record pointing at a `CODEX_HOME` the user has since moved away
/// from still get cleaned instead of orphaned.
#[test]
fn an_uninstall_cleans_a_recorded_file_at_a_config_dir_that_has_since_moved() {
    let dir = tempfile::tempdir().unwrap();
    let old = dir.path().join("old-codex");
    std::fs::create_dir_all(&old).unwrap();
    let old_env = old.to_string_lossy().into_owned();
    let then = Home::resolve(dir.path(), |key| {
        (key == "CODEX_HOME").then(|| old_env.clone())
    });
    ensure::install(&then, &[Agent::Codex], "local", Guard::PERMITTED).unwrap();
    let stale = codex::hooks_path(&then);
    assert!(stale.exists());

    // The user moves `CODEX_HOME` back to the default and Roost is told
    // to unwire. The record still names the old file.
    let now = Home::rooted(dir.path());
    std::fs::create_dir_all(now.agent_dir(Agent::Codex)).unwrap();
    let outcome = ensure::uninstall(&now, &[Agent::Codex], Guard::PERMITTED).unwrap();
    assert!(outcome.is_clean(), "{:?}", outcome.errors);

    assert!(
        !stale.exists(),
        "the file the record named was orphaned: {}",
        stale.display()
    );
    assert!(state::load(&now).unwrap().0.is_empty());
}

/// A refresh at a new directory keeps naming the old one while it still
/// holds Roost's entry. Cursor's hooks moved from `CURSOR_CONFIG_DIR` to
/// `$HOME/.cursor` (#717): the first install after that refreshes the
/// record at the new path, and `off` must still take the entry out of
/// the old file.
#[test]
fn a_refresh_after_the_config_dir_moved_keeps_the_old_file_for_off() {
    let dir = tempfile::tempdir().unwrap();
    let old = dir.path().join("cursor-config-dir");
    std::fs::create_dir_all(&old).unwrap();
    let then = Home::rooted(dir.path()).with_agent_dir(Agent::Cursor, &old);
    ensure::install(&then, &[Agent::Cursor], "local", Guard::PERMITTED).unwrap();
    let stale = cursor::hooks_path(&then);
    assert!(stale.exists());

    let now = Home::rooted(dir.path());
    std::fs::create_dir_all(now.agent_dir(Agent::Cursor)).unwrap();
    let refreshed = ensure::install(&now, &[Agent::Cursor], "local", Guard::PERMITTED).unwrap();
    assert_eq!(refreshed.refreshed, vec![Agent::Cursor]);
    assert!(cursor::hooks_path(&now).exists());

    ensure::uninstall(&now, &[Agent::Cursor], Guard::PERMITTED).unwrap();
    assert!(
        !stale.exists(),
        "the old file kept Roost's entry: {}",
        stale.display()
    );
    assert!(!cursor::hooks_path(&now).exists());
    assert!(state::load(&now).unwrap().0.is_empty());
}

/// Once the old file no longer holds Roost's entry, a refresh stops
/// naming it.
#[test]
fn a_refresh_drops_an_old_file_that_no_longer_holds_roosts_entry() {
    let dir = tempfile::tempdir().unwrap();
    let old = dir.path().join("cursor-config-dir");
    std::fs::create_dir_all(&old).unwrap();
    let then = Home::rooted(dir.path()).with_agent_dir(Agent::Cursor, &old);
    ensure::install(&then, &[Agent::Cursor], "local", Guard::PERMITTED).unwrap();
    std::fs::remove_file(cursor::hooks_path(&then)).unwrap();

    let now = Home::rooted(dir.path());
    std::fs::create_dir_all(now.agent_dir(Agent::Cursor)).unwrap();
    ensure::install(&now, &[Agent::Cursor], "local", Guard::PERMITTED).unwrap();

    let (record, _) = state::load(&now).unwrap();
    let files = &state::entry(&record, Agent::Cursor).unwrap().files;
    assert_eq!(
        files,
        &[cursor::hooks_path(&now).to_string_lossy().into_owned()]
    );
}

/// A file that is *not* already in the printer's layout still comes back
/// with every value and every key order the user had. What it does not
/// come back with is its original bytes, and that is the guarantee the
/// crate actually makes.
#[test]
fn a_non_canonical_file_is_restored_semantically_and_keeps_its_line_endings() {
    let dir = tempfile::tempdir().unwrap();
    let home = Home::rooted(dir.path());
    std::fs::create_dir_all(home.agent_dir(Agent::Claude)).unwrap();
    let path = claude::settings_path(&home);
    let original = "{\r\n\t\"model\":\"opus\",\r\n\t\"permissions\":{\"defaultMode\":\"a\\u0063cept\"},\r\n\t\"n\":18446744073709551617\r\n}\r\n";
    std::fs::write(&path, original).unwrap();
    let before = parse_file(&path);

    ensure::install(&home, &[Agent::Claude], "local", Guard::PERMITTED).unwrap();
    ensure::uninstall(&home, &[Agent::Claude], Guard::PERMITTED).unwrap();

    let after_text = std::fs::read_to_string(&path).unwrap();
    let after = Json::parse(after_text.as_bytes()).unwrap();
    assert_eq!(keys(&after), keys(&before));
    assert_eq!(after, before, "a value changed across the round trip");
    assert!(
        after_text.contains("\r\n") && !after_text.contains("\n\r"),
        "the file's line endings were rewritten:\n{after_text:?}"
    );
    assert!(
        after_text.contains("18446744073709551617"),
        "the number the user wrote was re-derived from an f64:\n{after_text}"
    );
}

/// The idempotency assertion the plan pins: a second run *plans* nothing.
/// mtimes are a secondary check at best — this is the one that means
/// "Roost will not rewrite your files every time it is asked".
#[test]
fn a_second_install_plans_zero_edits() {
    let (_dir, home) = fixture("all");
    wire_all(&home);

    for agent in EVERY {
        let plan = ensure::plan(agent, &home, &all()).unwrap();
        assert!(
            plan.is_noop(),
            "{} would edit {:?} again",
            agent.source(),
            plan.edits
                .iter()
                .map(|e| e.path().to_path_buf())
                .collect::<Vec<_>>()
        );
    }

    let second = ensure::install(&home, &EVERY, "local", Guard::PERMITTED).unwrap();
    assert!(second.wired.is_empty(), "{:?}", second.wired);
    assert!(second.refreshed.is_empty(), "{:?}", second.refreshed);
    assert_eq!(second.current.len(), EVERY.len());
    assert!(!second.wrote, "a no-op install wrote something");
}

/// The dotfile-manager case. Replacing the link with a regular file
/// forks the user's tracked tree and nothing ever tells them.
#[test]
fn a_symlinked_settings_file_is_written_through() {
    let (dir, home) = fixture("symlinked");
    let link = claude::settings_path(&home);
    let real = dir.path().join("dotfiles/claude-settings.json");
    assert!(link.symlink_metadata().unwrap().file_type().is_symlink());

    let outcome = ensure::install(&home, &[Agent::Claude], "local", Guard::PERMITTED).unwrap();
    assert!(outcome.is_clean(), "{:?}", outcome.errors);

    assert!(
        link.symlink_metadata().unwrap().file_type().is_symlink(),
        "the symlink was replaced by a regular file"
    );
    assert_eq!(
        parse_file(&real)
            .get("hooks")
            .and_then(|hooks| hooks.get("Stop"))
            .and_then(Json::as_array)
            .map(|groups| groups.len()),
        Some(1),
        "the write did not reach the link's target"
    );

    // And back out through the same link.
    let outcome = ensure::uninstall(&home, &[Agent::Claude], Guard::PERMITTED).unwrap();
    assert!(outcome.is_clean(), "{:?}", outcome.errors);
    assert!(link.symlink_metadata().unwrap().file_type().is_symlink());
    assert_eq!(
        std::fs::read_to_string(&real).unwrap(),
        std::fs::read_to_string(fixture_root("symlinked").join("dotfiles/claude-settings.json"))
            .unwrap()
    );
}

/// A file Roost cannot make sense of is left exactly as found — never
/// coerced into the shape Roost wanted, never rewritten.
#[test]
fn a_malformed_file_is_skipped_with_a_reason() {
    let (dir, home) = fixture("malformed");
    let before = snapshot(dir.path());

    let outcome = ensure::install(&home, &EVERY, "local", Guard::PERMITTED).unwrap();
    assert!(outcome.is_clean(), "{:?}", outcome.errors);

    let reasons: BTreeMap<&str, &SkipReason> = outcome
        .skipped
        .iter()
        .map(|skip| (skip.agent.source(), &skip.reason))
        .collect();
    assert!(
        matches!(
            reasons.get("claude"),
            Some(SkipReason::UnexpectedShape { .. })
        ),
        "{reasons:?}"
    );
    assert!(
        matches!(reasons.get("cursor"), Some(SkipReason::Unparseable { .. })),
        "{reasons:?}"
    );

    let after: BTreeMap<_, _> = snapshot(dir.path())
        .into_iter()
        .filter(|(path, _)| !path.starts_with(".config/roost"))
        .collect();
    assert_eq!(after, before);

    // An uninstall is just as careful.
    ensure::uninstall(&home, &EVERY, Guard::PERMITTED).unwrap();
    let after: BTreeMap<_, _> = snapshot(dir.path())
        .into_iter()
        .filter(|(path, _)| !path.starts_with(".config/roost"))
        .collect();
    assert_eq!(after, before);
}

/// Ownership is exact match. A user's own hook that mentions
/// `$ROOST_AGENT_HOOK` is theirs; so is a Roost entry they have edited,
/// which is reported instead of rewritten.
#[test]
fn a_foreign_entry_and_an_edited_one_both_survive() {
    let (dir, home) = fixture("foreign");
    let before = parse_file(&claude::settings_path(&home));

    // The fixture says what it means to: one hook that merely mentions
    // the variable, and one that is Roost's own string with a byte
    // changed.
    let commands: Vec<String> = before
        .get("hooks")
        .unwrap()
        .as_object()
        .unwrap()
        .iter()
        .flat_map(|(_, groups)| groups.as_array().unwrap().clone())
        .flat_map(|group| group.get("hooks").unwrap().as_array().unwrap().clone())
        .map(|h| h.get("command").unwrap().as_str().unwrap().to_string())
        .collect();
    assert_eq!(commands.len(), 2);
    assert!(commands.iter().all(|c| !is_roost_command(Agent::Claude, c)));
    assert_eq!(
        commands
            .iter()
            .filter(|c| looks_edited(Agent::Claude, c))
            .count(),
        1
    );

    let outcome = ensure::install(&home, &[Agent::Claude], "local", Guard::PERMITTED).unwrap();
    assert!(outcome.is_clean(), "{:?}", outcome.errors);
    assert_eq!(outcome.warnings.len(), 1, "{:?}", outcome.warnings);

    let after = parse_file(&claude::settings_path(&home));
    for (event, index) in [("Stop", 0usize), ("SessionStart", 0)] {
        let group = &after
            .get("hooks")
            .unwrap()
            .get(event)
            .unwrap()
            .as_array()
            .unwrap()[index];
        assert_eq!(
            group,
            &before
                .get("hooks")
                .unwrap()
                .get(event)
                .unwrap()
                .as_array()
                .unwrap()[index],
            "{event} lost the user's entry"
        );
    }

    // And an uninstall takes only what Roost wrote.
    ensure::uninstall(&home, &[Agent::Claude], Guard::PERMITTED).unwrap();
    assert_eq!(
        std::fs::read_to_string(claude::settings_path(&home)).unwrap(),
        std::fs::read_to_string(fixture_root("foreign").join(".claude/settings.json")).unwrap()
    );
    drop(dir);
}

/// `agent install <name>` writes the entries whatever the switches say,
/// and `agent uninstall` takes exactly those back out.
#[test]
fn an_explicit_install_wires_and_an_uninstall_takes_it_back() {
    let (_dir, home) = fixture("all");
    let outcome = ensure::install(&home, &[Agent::Codex], "local", Guard::PERMITTED).unwrap();
    assert_eq!(outcome.wired, vec![Agent::Codex]);
    assert!(std::fs::read_to_string(codex::hooks_path(&home))
        .unwrap()
        .contains("agent-hook codex"));

    let outcome = ensure::uninstall(&home, &EVERY, Guard::PERMITTED).unwrap();
    assert_eq!(outcome.removed, vec![Agent::Codex]);
    assert!(!std::fs::read_to_string(codex::hooks_path(&home))
        .unwrap()
        .contains("agent-hook codex"));
}

/// An uninstall on a machine Roost never wired must be inert — no
/// record, no touched file, nothing.
#[test]
fn an_uninstall_with_nothing_to_remove_writes_nothing() {
    let (dir, home) = fixture("all");
    let before = snapshot(dir.path());

    let outcome = ensure::uninstall(&home, &EVERY, Guard::PERMITTED).unwrap();
    assert!(outcome.is_clean(), "{:?}", outcome.errors);
    assert!(outcome.removed.is_empty());
    assert!(
        !outcome.wrote,
        "the uninstall wrote something with nothing to remove"
    );
    // Roost's own lock file is the one thing that appears — taking the
    // lock is how "nothing happened" is established in the first place.
    let after: BTreeMap<_, _> = snapshot(dir.path())
        .into_iter()
        .filter(|(path, _)| !path.starts_with(".config/roost"))
        .collect();
    assert_eq!(after, before);
    assert!(!home.record_path().exists());
}

/// Uninstalling every agent leaves nothing of Roost's behind, the state
/// record included.
#[test]
fn an_uninstall_of_every_agent_clears_the_record() {
    let (_dir, home) = fixture("all");
    wire_all(&home);
    assert!(state::entry(&state::load(&home).unwrap().0, Agent::Grok).is_some());

    let outcome = ensure::uninstall(&home, &EVERY, Guard::PERMITTED).unwrap();
    assert!(outcome.is_clean(), "{:?}", outcome.errors);
    assert!(!grok::hooks_path(&home).exists());
    assert!(!opencode::plugin_path(&home).exists());
    assert!(
        state::load(&home).unwrap().0.is_empty(),
        "the record survived the uninstall"
    );
}

/// Two installs at once. The lock spans plan **and** apply, so the second
/// sees the first's result rather than a pre-image of it — without that,
/// both would plan an append and the file would end up with Roost's
/// entry twice, or with one of the two writes lost.
#[test]
fn two_concurrent_installs_leave_exactly_one_entry() {
    let (_dir, home) = fixture("all");
    let a = home.clone();
    let b = home.clone();

    let left = std::thread::spawn(move || ensure::install(&a, &EVERY, "local", Guard::PERMITTED));
    let right = std::thread::spawn(move || ensure::install(&b, &EVERY, "local", Guard::PERMITTED));
    for outcome in [
        left.join().unwrap().unwrap(),
        right.join().unwrap().unwrap(),
    ] {
        assert!(outcome.is_clean(), "{:?}", outcome.errors);
    }

    let settings = parse_file(&claude::settings_path(&home));
    for event in roost_agent::CLAUDE_HOOK_EVENTS {
        let ours = settings
            .get("hooks")
            .unwrap()
            .get(event)
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .filter(|group| {
                group
                    .get("hooks")
                    .and_then(Json::as_array)
                    .is_some_and(|handlers| {
                        handlers.iter().any(|h| {
                            h.get("command")
                                .and_then(Json::as_str)
                                .is_some_and(|c| is_roost_command(Agent::Claude, c))
                        })
                    })
            })
            .count();
        assert_eq!(ours, 1, "{event} carries {ours} Roost entries");
    }
}

/// A user editing the file between the read and the write is the race
/// the lock cannot cover — a hand edit takes no lock. The digest
/// re-check turns it into a reported skip instead of a lost edit.
#[test]
fn a_user_edit_between_plan_and_apply_is_refused_not_clobbered() {
    let (_dir, home) = fixture("all");
    let plan = ensure::plan(Agent::Claude, &home, &all()).unwrap();
    assert!(!plan.is_noop());

    let path = claude::settings_path(&home);
    let edited = std::fs::read_to_string(&path)
        .unwrap()
        .replace("\"opus\"", "\"sonnet\"");
    std::fs::write(&path, &edited).unwrap();

    let err = crate::apply(&plan, Guard::PERMITTED).unwrap_err();
    assert!(
        matches!(err, crate::InstallError::ChangedUnderneath { .. }),
        "{err:?}"
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), edited);
}

/// The harness jail. `ROOST_TEST_MODE=1` is set on every e2e lane, and
/// a lane that wrote into a real `~/.claude` would be a bug no assertion
/// could take back.
#[test]
fn the_test_mode_refusal_stops_every_verb_before_it_writes() {
    let (dir, home) = fixture("all");
    let before = snapshot(dir.path());
    let jailed = Guard {
        test_mode: true,
        forced: false,
    };

    for result in [
        ensure::set_hooks(&home, &all(), jailed).map(drop),
        ensure::install(&home, &EVERY, "local", jailed).map(drop),
        ensure::uninstall(&home, &EVERY, jailed).map(drop),
        crate::retire::retire(&home, jailed, false).map(drop),
    ] {
        assert!(matches!(
            result.unwrap_err(),
            crate::InstallError::TestModeRefused
        ));
    }
    assert_eq!(snapshot(dir.path()), before);

    // And the explicit override lets a test that means it through.
    let forced = Guard {
        test_mode: true,
        forced: true,
    };
    assert!(ensure::install(&home, &EVERY, "local", forced)
        .unwrap()
        .is_clean());
}

/// An agent that is not installed is not a problem to report — it is a
/// named skip, and Roost never creates the directory that would make it
/// look installed.
#[test]
fn an_absent_agent_is_skipped_and_gets_no_directory() {
    let dir = tempfile::tempdir().unwrap();
    let home = Home::rooted(dir.path());
    let outcome = ensure::install(&home, &EVERY, "local", Guard::PERMITTED).unwrap();

    assert!(outcome.wired.is_empty());
    assert_eq!(outcome.skipped.len(), EVERY.len());
    assert!(outcome
        .skipped
        .iter()
        .all(|s| matches!(s.reason, SkipReason::NotPresent)));
    for agent in EVERY {
        assert!(!home.agent_dir(agent).exists(), "{}", agent.source());
    }
}

#[test]
fn status_reports_present_wired_and_current_per_agent() {
    let (_dir, home) = fixture("all");
    let before = ensure::status(&home, &all()).unwrap();
    assert_eq!(before.len(), EVERY.len());
    assert!(before.iter().all(|s| s.present));
    assert!(before.iter().all(|s| s.wired.is_none()));
    assert!(before.iter().all(|s| !s.up_to_date));

    wire_all(&home);
    let after = ensure::status(&home, &all()).unwrap();
    assert!(after
        .iter()
        .all(|s| s.wired == Some(crate::INTEGRATION_VERSION)));
    assert!(after.iter().all(|s| s.up_to_date));
    assert!(after.iter().all(|s| !s.noticed), "the toast fired early");

    crate::mark_noticed(&home, &EVERY).unwrap();
    assert!(ensure::status(&home, &all())
        .unwrap()
        .iter()
        .all(|s| s.noticed));
}

fn row(rows: &[ensure::Status], agent: Agent) -> &ensure::Status {
    rows.iter().find(|row| row.agent == agent).expect("a row")
}

/// An install naming one agent wires that agent and **touches nobody
/// else's file**. The bytes are asserted, not the outcome's lists — a
/// skip that still wrote would report itself correctly and be exactly
/// the bug.
#[test]
fn an_install_wires_what_it_names_and_only_that() {
    let (dir, home) = fixture("all");
    let untouched = snapshot(dir.path());

    let outcome = ensure::install(&home, &[Agent::Claude], "local", Guard::PERMITTED).unwrap();
    assert!(outcome.is_clean(), "{:?}", outcome.errors);

    let after = snapshot(dir.path());
    for agent in others(Agent::Claude) {
        for file in crate::owned_files(&home, agent) {
            let rel = file.strip_prefix(dir.path()).unwrap();
            assert_eq!(
                after.get(rel).map(|b| String::from_utf8_lossy(b)),
                untouched.get(rel).map(|b| String::from_utf8_lossy(b)),
                "{}: {} changed",
                agent.source(),
                rel.display()
            );
        }
    }
    assert_eq!(outcome.wired, vec![Agent::Claude]);
    assert!(outcome.skipped.is_empty(), "{:?}", outcome.skipped);
}

/// A refresh reaches the agent an install names and stops there. The
/// stale entry of an agent nobody named is not Roost's to bring
/// forward — rewriting it would be a write into a file the user never
/// asked about, dressed up as maintenance.
#[test]
fn a_stale_entry_is_refreshed_only_for_the_named_agent() {
    let (_dir, home) = fixture("all");
    wire_all(&home);

    let rewind = |agent: Agent| -> String {
        let file = crate::owned_files(&home, agent)[0].clone();
        let text = std::fs::read_to_string(&file).unwrap();
        let rewound = text.replace(
            &escaped(&installed_command(agent)),
            &escaped(&owned_commands(agent)[1]),
        );
        assert_ne!(
            rewound,
            text,
            "{}: the rewind matched nothing",
            agent.source()
        );
        std::fs::write(&file, &rewound).unwrap();
        rewound
    };
    rewind(Agent::Claude);
    let cursor_was = rewind(Agent::Cursor);

    let outcome = ensure::install(&home, &[Agent::Claude], "local", Guard::PERMITTED).unwrap();
    assert_eq!(
        std::fs::read_to_string(cursor::hooks_path(&home)).unwrap(),
        cursor_was,
        "an unnamed agent's stale entry was rewritten"
    );
    assert!(std::fs::read_to_string(claude::settings_path(&home))
        .unwrap()
        .contains(&escaped(&installed_command(Agent::Claude))));
    assert_eq!(outcome.refreshed, vec![Agent::Claude]);
}

/// An empty switch list is `off` in the file, never an empty value: an
/// empty `agent-integration` reads as an absent key, which hands the
/// decision back to the defaults — every agent on.
#[test]
fn switching_every_agent_off_writes_off_not_an_empty_value() {
    let (_dir, home) = fixture("all");
    ensure::set_hooks(&home, &all(), Guard::PERMITTED).unwrap();

    assert!(ensure::set_hooks(&home, &allow(&[]), Guard::PERMITTED).unwrap());
    let text = std::fs::read_to_string(home.config_path()).unwrap();
    assert!(text.contains("agent-integration = off"), "{text}");
    assert_eq!(hooks_key(&home), "agent-hooks = off");
}

/// A `config.conf` symlinked into a dotfiles repo survives a key write:
/// a rename onto the link would quietly detach the file the user's repo
/// tracks.
#[test]
fn a_symlinked_config_is_written_through_not_replaced() {
    let (dir, home) = fixture("all");
    let real = dir.path().join("dotfiles/roost.conf");
    std::fs::create_dir_all(real.parent().unwrap()).unwrap();
    std::fs::write(
        &real,
        "theme = roost-dark
",
    )
    .unwrap();
    let link = home.config_path();
    std::fs::create_dir_all(link.parent().unwrap()).unwrap();
    let _ = std::fs::remove_file(link);
    std::os::unix::fs::symlink(&real, link).unwrap();

    ensure::set_hooks(&home, &allow(&[Agent::Claude]), Guard::PERMITTED).unwrap();

    assert!(
        link.symlink_metadata().unwrap().file_type().is_symlink(),
        "the key write replaced the symlink with a regular file"
    );
    let text = std::fs::read_to_string(&real).unwrap();
    assert!(
        text.contains("agent-integration = claude, -codex, -grok, -opencode"),
        "{text}"
    );
    assert!(text.contains("theme = roost-dark"), "{text}");
}

/// A config that cannot be written fails at `config.lock`, which lives
/// beside the resolved config rather than under `~/.config/roost`, and
/// touches no agent file.
#[test]
fn a_config_that_cannot_be_written_wires_nothing() {
    use std::os::unix::fs::PermissionsExt;

    let (dir, home) = fixture("all");
    let locked = dir.path().join("locked");
    std::fs::create_dir(&locked).unwrap();
    let config = locked.join("config.conf").to_string_lossy().into_owned();
    // `ROOST_CONFIG` moves the config **and its lock**; the state record
    // stays under `.config/roost`, so this test fails on the config
    // directory and on nothing else.
    let home = Home::resolve(home.path(), |key| {
        (key == "ROOST_CONFIG").then(|| config.clone())
    });
    let before = snapshot(dir.path());
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();

    let refused = ensure::set_hooks(&home, &all(), Guard::PERMITTED).unwrap_err();

    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
    let crate::InstallError::ReadOnly { path } = &refused else {
        panic!("{refused:?}");
    };
    assert_eq!(
        path,
        &locked.join("config.lock"),
        "the refusal must name the lock beside the config it could not create"
    );
    let agent_files = |snap: BTreeMap<PathBuf, Vec<u8>>| -> BTreeMap<PathBuf, Vec<u8>> {
        snap.into_iter()
            .filter(|(path, _)| !path.starts_with(".config/roost") && !path.starts_with("locked"))
            .collect()
    };
    assert_eq!(agent_files(snapshot(dir.path())), agent_files(before));
}

/// Whether the mode names this agent, and which files its entries live
/// in.
#[test]
fn status_carries_the_allow_flag_and_the_files_a_row_would_touch() {
    let (_dir, home) = fixture("all");
    let rows = ensure::status(&home, &allow(&[Agent::Codex])).unwrap();

    assert!(row(&rows, Agent::Codex).allowed);
    assert!(!row(&rows, Agent::Claude).allowed);
    // codex owns two: the handlers, and the trust hashes that stop it
    // asking about them.
    assert_eq!(
        row(&rows, Agent::Codex).files,
        vec![codex::hooks_path(&home), codex::config_path(&home)]
    );
    for agent in EVERY {
        assert!(!row(&rows, agent).files.is_empty(), "{}", agent.source());
    }
}

/// The retire step: strict removal of the entries this build no longer
/// delivers by file, once, with backups. One case per row of the note's
/// "What Roost may remove" tables.
mod retire_cases {
    use super::*;
    use crate::jsonedit;
    use crate::retire::{self, Leftover, LeftoverReason, RETIRE_VERSION};
    use roost_agent::ALL_AGENTS;

    fn retire_now(home: &Home) -> crate::RetireOutcome {
        let outcome = retire::retire(home, Guard::PERMITTED, false).unwrap();
        assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
        outcome
    }

    fn user_files(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
        snapshot(dir)
            .into_iter()
            .filter(|(path, _)| !path.starts_with(".config/roost"))
            .collect()
    }

    fn key_line(home: &Home, key: &str) -> Option<String> {
        std::fs::read_to_string(home.config_path())
            .unwrap_or_default()
            .lines()
            .find_map(|line| {
                let (k, v) = line.split_once('=')?;
                (k.trim() == key).then(|| v.trim().to_string())
            })
    }

    fn reasons(outcome: &crate::RetireOutcome, agent: Agent) -> Vec<LeftoverReason> {
        outcome
            .leftovers
            .iter()
            .filter(|(a, _)| *a == agent)
            .map(|(_, l)| l.reason)
            .collect()
    }

    fn handler(agent: Agent, timeout: u64) -> Json {
        jsonedit::handler(&installed_command(agent), timeout, None)
    }

    fn group(handlers: Vec<Json>) -> Json {
        Json::Object(vec![("hooks".to_string(), Json::Array(handlers))])
    }

    /// A Claude `settings.json` holding `events`, each a list of groups,
    /// written in the printer's layout.
    fn write_claude(home: &Home, events: Vec<(&str, Vec<Json>)>) -> PathBuf {
        let path = claude::settings_path(home);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let hooks = Json::Object(
            events
                .into_iter()
                .map(|(event, groups)| (event.to_string(), Json::Array(groups)))
                .collect(),
        );
        let doc = Json::Object(vec![
            ("model".to_string(), Json::String("opus".to_string())),
            ("hooks".to_string(), hooks),
        ]);
        std::fs::write(&path, doc.render(&Style::default())).unwrap();
        path
    }

    fn claude_text(home: &Home) -> String {
        std::fs::read_to_string(claude::settings_path(home)).unwrap()
    }

    /// The upgrade path: a machine wired by v0.1.0 for every agent, Cursor
    /// included, comes back to its pre-Roost bytes (DL-38).
    #[test]
    fn an_upgrade_restores_every_agent_byte_for_byte() {
        let (dir, home) = fixture("all");
        let before = user_files(dir.path());
        wire_all(&home);
        roost_ui_model::config::set_key(
            home.config_path(),
            "agent-hooks",
            "claude, codex, grok, cursor, opencode",
        )
        .unwrap();
        let on_before: Vec<bool> = ALL_AGENTS.iter().map(|a| agent_on(&home, *a)).collect();

        let outcome = retire_now(&home);
        assert_eq!(outcome.retired, EVERY.to_vec());
        assert!(outcome.leftovers.is_empty(), "{:?}", outcome.leftovers);
        assert_eq!(outcome.unnoticed, outcome.retired);

        let after = user_files(dir.path());
        for (path, bytes) in &after {
            let want = before
                .get(path)
                .unwrap_or_else(|| panic!("{} was left", path.display()));
            assert_eq!(
                String::from_utf8_lossy(bytes),
                String::from_utf8_lossy(want),
                "{}",
                path.display()
            );
        }
        for path in before.keys() {
            assert!(after.contains_key(path), "{} was deleted", path.display());
        }

        // The answer carries over without Cursor, and the shadow says
        // `off`, so no older build puts anything back.
        assert_eq!(
            key_line(&home, "agent-integration").as_deref(),
            Some("claude, codex, grok, opencode")
        );
        assert_eq!(key_line(&home, "agent-hooks").as_deref(), Some("off"));
        let on_after: Vec<bool> = ALL_AGENTS.iter().map(|a| agent_on(&home, *a)).collect();
        assert_eq!(on_after, on_before, "the carry-over switched an agent");
    }

    fn agent_on(home: &Home, agent: Agent) -> bool {
        roost_ui_model::config::RoostConfig::parse(
            &std::fs::read_to_string(home.config_path()).unwrap(),
        )
        .agent_on(agent)
    }

    /// Every changed file has a private backup, and the index names its
    /// original.
    #[test]
    fn every_changed_file_is_backed_up_first() {
        use std::os::unix::fs::PermissionsExt;
        let (_dir, home) = fixture("all");
        wire_all(&home);
        let settings = std::fs::read(claude::settings_path(&home)).unwrap();
        retire_now(&home);

        let tombstones = retire::load(&home).unwrap();
        let claude = &tombstones["claude"];
        assert!(claude.finished());
        assert_eq!(claude.version, RETIRE_VERSION);
        assert_eq!(claude.backups.len(), 1);
        let backup = Path::new(&claude.backups[0]);
        assert_eq!(std::fs::read(backup).unwrap(), settings);
        assert_eq!(
            std::fs::metadata(backup).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let dir = backup.parent().unwrap();
        assert_eq!(
            std::fs::metadata(dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        let index: Vec<retire::BackupEntry> = serde_json::from_slice(
            &std::fs::read(retire::backups_dir(&home).join("index.json")).unwrap(),
        )
        .unwrap();
        assert!(index.iter().any(|e| e.backup == claude.backups[0]
            && e.original == claude::settings_path(&home).display().to_string()));
        // Grok's and opencode's files are deleted, and backed up first.
        assert_eq!(tombstones["grok"].backups.len(), 1);
        assert_eq!(tombstones["opencode"].backups.len(), 1);
    }

    /// Once per version: a second run writes nothing, backs up nothing
    /// and announces nothing new; the toast flag flips once.
    #[test]
    fn a_second_retire_writes_nothing() {
        let (dir, home) = fixture("all");
        wire_all(&home);
        let first = retire_now(&home);
        let after_first = snapshot(dir.path());

        let second = retire_now(&home);
        assert!(!second.wrote);
        assert!(second.retired.is_empty());
        assert_eq!(second.unnoticed, first.unnoticed);
        assert_eq!(snapshot(dir.path()), after_first);

        assert!(retire::mark_noticed(&home, &first.unnoticed).unwrap());
        assert!(retire_now(&home).unnoticed.is_empty());
    }

    /// A lost record and tombstone re-run to a no-op: no backup, no
    /// toast.
    #[test]
    fn a_lost_record_reruns_to_nothing() {
        let (_dir, home) = fixture("all");
        wire_all(&home);
        retire_now(&home);
        std::fs::remove_file(retire::tombstone_path(&home)).unwrap();
        std::fs::remove_dir_all(retire::backups_dir(&home)).unwrap();

        let outcome = retire_now(&home);
        assert!(outcome.retired.is_empty());
        assert!(outcome.unnoticed.is_empty());
        assert!(!retire::backups_dir(&home).exists());
    }

    #[test]
    fn a_group_with_a_matcher_is_left_as_annotated() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home::rooted(dir.path());
        let mut annotated = group(vec![handler(Agent::Claude, 10)]);
        annotated.insert("matcher", Json::String("Bash".to_string()));
        write_claude(&home, vec![("PreToolUse", vec![annotated])]);
        let before = claude_text(&home);

        let outcome = retire_now(&home);
        assert_eq!(
            reasons(&outcome, Agent::Claude),
            [LeftoverReason::Annotated]
        );
        assert_eq!(claude_text(&home), before);
    }

    #[test]
    fn a_changed_timeout_is_left_as_edited() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home::rooted(dir.path());
        std::fs::create_dir_all(home.agent_dir(Agent::Claude)).unwrap();
        ensure::install(&home, &[Agent::Claude], "local", Guard::PERMITTED).unwrap();
        write_claude(
            &home,
            vec![("Stop", vec![group(vec![handler(Agent::Claude, 30)])])],
        );
        let before = claude_text(&home);

        let outcome = retire_now(&home);
        assert_eq!(reasons(&outcome, Agent::Claude), [LeftoverReason::Edited]);
        assert_eq!(claude_text(&home), before);
        // The leftover keeps the record's facts for an explicit uninstall.
        assert!(!retire::load(&home).unwrap()["claude"].leftovers.is_empty());
        let (record, _) = state::load(&home).unwrap();
        assert!(
            record["claude"].noticed,
            "a kept entry is still on the toast list"
        );
    }

    #[test]
    fn a_second_exact_copy_is_left_as_duplicate() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home::rooted(dir.path());
        write_claude(
            &home,
            vec![(
                "Stop",
                vec![
                    group(vec![handler(Agent::Claude, 10)]),
                    group(vec![handler(Agent::Claude, 10)]),
                ],
            )],
        );

        let outcome = retire_now(&home);
        assert_eq!(
            reasons(&outcome, Agent::Claude),
            [LeftoverReason::Duplicate]
        );
        let (ours, _) = commands_on_disk(&home, Agent::Claude);
        assert_eq!(ours.len(), 1, "exactly the first copy goes");

        // The copy the retire itself left is a leftover, not an entry
        // that came back.
        let tombstones = retire::load(&home).unwrap();
        assert!(!retire::came_back(&home, Agent::Claude, &tombstones));
        let status = ensure::status(&home, &all()).unwrap();
        assert!(!row(&status, Agent::Claude).came_back);
    }

    #[test]
    fn a_compact_file_is_left_untouched_as_would_reformat() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home::rooted(dir.path());
        let path = claude::settings_path(&home);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let compact = format!(
            r#"{{"hooks":{{"Stop":[{{"hooks":[{{"type":"command","command":"{}","timeout":10}}]}}]}}}}"#,
            escaped(&installed_command(Agent::Claude))
        );
        std::fs::write(&path, &compact).unwrap();

        let outcome = retire_now(&home);
        assert_eq!(
            reasons(&outcome, Agent::Claude),
            [LeftoverReason::WouldReformat]
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), compact);
        assert!(!retire::backups_dir(&home).exists());
    }

    /// v1, v2 and v3 entries on three events beside a user hook come out
    /// with only the user hook, and the bytes outside the removed spans
    /// are what the user wrote.
    #[test]
    fn every_past_version_goes_and_the_user_hook_stays() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home::rooted(dir.path());
        let owned = owned_commands(Agent::Claude);
        let user = jsonedit::handler("my-notify --stop", 5, None);
        let entry = |command: &str| jsonedit::handler(command, 10, None);
        write_claude(
            &home,
            vec![
                (
                    "Stop",
                    vec![group(vec![user.clone()]), group(vec![entry(&owned[0])])],
                ),
                ("SessionStart", vec![group(vec![entry(&owned[1])])]),
                ("Notification", vec![group(vec![entry(&owned[2])])]),
            ],
        );

        retire_now(&home);
        let expected = Json::Object(vec![
            ("model".to_string(), Json::String("opus".to_string())),
            (
                "hooks".to_string(),
                Json::Object(vec![(
                    "Stop".to_string(),
                    Json::Array(vec![group(vec![user])]),
                )]),
            ),
        ]);
        assert_eq!(claude_text(&home), expected.render(&Style::default()));
    }

    #[test]
    fn opencode_goes_only_when_byte_identical() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home::rooted(dir.path());
        std::fs::create_dir_all(home.agent_dir(Agent::Opencode)).unwrap();
        ensure::install(&home, &[Agent::Opencode], "local", Guard::PERMITTED).unwrap();
        let path = opencode::plugin_path(&home);
        let mut edited = std::fs::read_to_string(&path).unwrap();
        edited.push_str("// mine\n");
        std::fs::write(&path, &edited).unwrap();

        let outcome = retire_now(&home);
        assert_eq!(reasons(&outcome, Agent::Opencode), [LeftoverReason::Edited]);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), edited);

        let dir = tempfile::tempdir().unwrap();
        let home = Home::rooted(dir.path());
        std::fs::create_dir_all(home.agent_dir(Agent::Opencode)).unwrap();
        ensure::install(&home, &[Agent::Opencode], "local", Guard::PERMITTED).unwrap();
        assert_eq!(retire_now(&home).retired, [Agent::Opencode]);
        assert!(!opencode::plugin_path(&home).exists());
    }

    #[test]
    fn grok_roost_json_goes_only_when_it_is_ours() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home::rooted(dir.path());
        std::fs::create_dir_all(home.agent_dir(Agent::Grok)).unwrap();
        ensure::install(&home, &[Agent::Grok], "local", Guard::PERMITTED).unwrap();
        let path = grok::hooks_path(&home);
        let text = std::fs::read_to_string(&path).unwrap();
        let mut doc = Json::parse(text.as_bytes()).unwrap();
        let first_event = doc.get("hooks").unwrap().as_object().unwrap()[0].0.clone();
        doc.get_mut("hooks")
            .unwrap()
            .get_mut(&first_event)
            .unwrap()
            .as_array_mut()
            .unwrap()[0]
            .insert("matcher", Json::String("Bash".to_string()));
        let annotated = doc.render(&Style::default());
        std::fs::write(&path, &annotated).unwrap();

        let outcome = retire_now(&home);
        assert_eq!(reasons(&outcome, Agent::Grok), [LeftoverReason::Foreign]);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), annotated);

        let dir = tempfile::tempdir().unwrap();
        let home = Home::rooted(dir.path());
        std::fs::create_dir_all(home.agent_dir(Agent::Grok)).unwrap();
        ensure::install(&home, &[Agent::Grok], "local", Guard::PERMITTED).unwrap();
        assert_eq!(retire_now(&home).retired, [Agent::Grok]);
        assert!(!grok::hooks_path(&home).exists());
    }

    fn codex_home() -> (TempDir, Home) {
        let dir = tempfile::tempdir().unwrap();
        let home = Home::rooted(dir.path());
        std::fs::create_dir_all(home.agent_dir(Agent::Codex)).unwrap();
        ensure::install(&home, &[Agent::Codex], "local", Guard::PERMITTED).unwrap();
        (dir, home)
    }

    fn state_hashes(home: &Home) -> Vec<String> {
        let text = std::fs::read_to_string(codex::config_path(home)).unwrap_or_default();
        text.lines()
            .filter_map(|l| l.trim().strip_prefix("trusted_hash = "))
            .map(|h| h.trim_matches('"').to_string())
            .collect()
    }

    /// A clean Codex comes back to nothing: handlers, trust keys and the
    /// `[features] hooks` Roost turned on, from the recorded pre-image.
    #[test]
    fn codex_retires_across_both_files() {
        let (dir, home) = codex_home();
        assert!(!state_hashes(&home).is_empty());
        let outcome = retire_now(&home);
        assert_eq!(outcome.retired, [Agent::Codex]);
        assert!(!codex::hooks_path(&home).exists());
        assert!(!codex::config_path(&home).exists());
        assert_eq!(
            user_files(dir.path()),
            BTreeMap::new(),
            "something of Roost's was left"
        );
    }

    /// An edited handler keeps the non-canonical trust key it runs
    /// under; an orphaned canonical one goes.
    #[test]
    fn codex_trust_follows_the_handler() {
        let (_dir, home) = codex_home();
        let path = codex::hooks_path(&home);
        let mut doc = parse_file(&path);
        // Edit the Stop handler's timeout and re-trust it as codex would.
        let stop = doc
            .get_mut("hooks")
            .unwrap()
            .get_mut("Stop")
            .unwrap()
            .as_array_mut()
            .unwrap();
        stop[0].get_mut("hooks").unwrap().as_array_mut().unwrap()[0]
            .insert("timeout", Json::Number(20u64.into()));
        std::fs::write(&path, doc.render(&Style::default())).unwrap();
        ensure::install(&home, &[Agent::Codex], "local", Guard::PERMITTED).ok();
        // Re-read: the install refreshes Roost's entries to the shape it
        // writes, so put the edit back after it and trust it by hand.
        let mut doc = parse_file(&path);
        doc.get_mut("hooks")
            .unwrap()
            .get_mut("Stop")
            .unwrap()
            .as_array_mut()
            .unwrap()[0]
            .get_mut("hooks")
            .unwrap()
            .as_array_mut()
            .unwrap()[0]
            .insert("timeout", Json::Number(20u64.into()));
        std::fs::write(&path, doc.render(&Style::default())).unwrap();
        let edited_hash = codex_hash::trusted_hash(
            "Stop",
            None,
            &Handler {
                command: installed_command(Agent::Codex),
                timeout_sec: Some(20),
                is_async: false,
                status_message: None,
                additional_context_limit: None,
            },
        )
        .unwrap();
        let config = std::fs::read_to_string(codex::config_path(&home)).unwrap();
        let canonical_stop = codex_hash::trusted_hash(
            "Stop",
            None,
            &Handler::roost(installed_command(Agent::Codex), HOOK_TIMEOUT_SECS),
        )
        .unwrap();
        std::fs::write(
            codex::config_path(&home),
            config.replace(&canonical_stop, &edited_hash),
        )
        .unwrap();

        let outcome = retire_now(&home);
        assert_eq!(reasons(&outcome, Agent::Codex), [LeftoverReason::Edited]);
        assert_eq!(state_hashes(&home), [edited_hash]);
        let (ours, _) = commands_on_disk(&home, Agent::Codex);
        assert_eq!(ours.len(), 1, "only the edited Stop handler stays");
        // `[features] hooks` stays on while a hook remains.
        assert!(std::fs::read_to_string(codex::config_path(&home))
            .unwrap()
            .contains("hooks = true"));
    }

    #[test]
    fn an_orphaned_canonical_trust_key_goes_and_a_foreign_one_stays() {
        let (_dir, home) = codex_home();
        std::fs::remove_file(codex::hooks_path(&home)).unwrap();
        let config = codex::config_path(&home);
        let mut text = std::fs::read_to_string(&config).unwrap();
        text.push_str(&format!(
            "\n[hooks.state.\"{}:stop:0:1\"]\ntrusted_hash = \"sha256:{}\"\n",
            codex::hooks_path(&home).display(),
            "0".repeat(64)
        ));
        std::fs::write(&config, text).unwrap();

        retire_now(&home);
        assert_eq!(state_hashes(&home), [format!("sha256:{}", "0".repeat(64))]);
    }

    /// Codex keys trust by position, so an exact handler with the user's
    /// own handler after it on its event stays, as `shifted`.
    #[test]
    fn a_codex_handler_something_follows_is_left_as_shifted() {
        let (_dir, home) = codex_home();
        let path = codex::hooks_path(&home);
        let mut doc = parse_file(&path);
        doc.get_mut("hooks")
            .unwrap()
            .get_mut("Stop")
            .unwrap()
            .as_array_mut()
            .unwrap()
            .push(group(vec![jsonedit::handler("my-stop", 5, Some(false))]));
        std::fs::write(&path, doc.render(&Style::default())).unwrap();

        let outcome = retire_now(&home);
        assert_eq!(reasons(&outcome, Agent::Codex), [LeftoverReason::Shifted]);
        let (ours, theirs) = commands_on_disk(&home, Agent::Codex);
        assert_eq!((ours.len(), theirs), (1, vec!["my-stop".to_string()]));
        // The handler that stays keeps its canonical trust key: one left
        // on an event with a Roost handler is never taken.
        let canonical_stop = codex_hash::trusted_hash(
            "Stop",
            None,
            &Handler::roost(installed_command(Agent::Codex), HOOK_TIMEOUT_SECS),
        )
        .unwrap();
        assert_eq!(state_hashes(&home), [canonical_stop]);

        let tombstones = retire::load(&home).unwrap();
        let mut doc = parse_file(&path);
        let stop = doc
            .get_mut("hooks")
            .unwrap()
            .get_mut("Stop")
            .unwrap()
            .as_array_mut()
            .unwrap();
        stop.pop();
        std::fs::write(&path, doc.render(&Style::default())).unwrap();
        assert!(!retire::came_back(&home, Agent::Codex, &tombstones));
    }

    fn cursor_home(key: Option<&str>) -> (TempDir, Home) {
        let dir = tempfile::tempdir().unwrap();
        let home = Home::rooted(dir.path());
        std::fs::create_dir_all(home.agent_dir(Agent::Cursor)).unwrap();
        std::fs::create_dir_all(home.agent_dir(Agent::Claude)).unwrap();
        ensure::install(
            &home,
            &[Agent::Cursor, Agent::Claude],
            "local",
            Guard::PERMITTED,
        )
        .unwrap();
        // `install` answered the key; put the case's own answer in place.
        let config = home.config_path();
        std::fs::write(config, key.map(|k| format!("{k}\n")).unwrap_or_default()).unwrap();
        (dir, home)
    }

    /// Cursor is retired like every other agent, whatever the keys say
    /// (DL-38): the file Roost created goes, backed up first, and an
    /// unanswered key stays unanswered.
    #[test]
    fn cursor_is_retired_whatever_the_key_says() {
        for key in [
            None,
            Some("agent-integration = cursor"),
            Some("agent-hooks = cursor"),
        ] {
            let (_dir, home) = cursor_home(key);
            let wired = std::fs::read(cursor::hooks_path(&home)).unwrap();
            let outcome = retire_now(&home);
            assert_eq!(outcome.retired, [Agent::Claude, Agent::Cursor], "{key:?}");
            assert!(!cursor::hooks_path(&home).exists(), "{key:?}");
            let tombstones = retire::load(&home).unwrap();
            assert!(tombstones["cursor"].finished(), "{key:?}");
            let backups = &tombstones["cursor"].backups;
            assert_eq!(backups.len(), 1, "{key:?}");
            assert_eq!(std::fs::read(&backups[0]).unwrap(), wired, "{key:?}");
            if key.is_none() {
                assert_eq!(
                    key_line(&home, "agent-integration"),
                    None,
                    "an answer was invented"
                );
            }
        }
    }

    /// The carry-over spells an answered `agent-hooks` as switches, Cursor
    /// dropped, unless `agent-integration` already answers; either way the
    /// shadow becomes `off`.
    #[test]
    fn the_carry_over_turns_the_shadow_off() {
        for (key, integration) in [
            ("agent-hooks = cursor", "-claude, -codex, -grok, -opencode"),
            (
                "agent-hooks = claude, cursor",
                "claude, -codex, -grok, -opencode",
            ),
            (
                "agent-integration = -opencode\nagent-hooks = cursor",
                "-opencode",
            ),
        ] {
            let (_dir, home) = cursor_home(Some(key));
            retire_now(&home);
            assert_eq!(
                key_line(&home, "agent-integration").as_deref(),
                Some(integration),
                "{key}"
            );
            assert_eq!(
                key_line(&home, "agent-hooks").as_deref(),
                Some("off"),
                "{key}"
            );
        }
    }

    /// `agent-hooks = off` with exact entries on disk: retired, and the
    /// answer stays off in both keys.
    #[test]
    fn off_with_entries_on_disk_retires_and_stays_off() {
        let (_dir, home) = cursor_home(Some("agent-hooks = off"));
        let outcome = retire_now(&home);
        assert_eq!(outcome.retired, [Agent::Claude, Agent::Cursor]);
        assert_eq!(key_line(&home, "agent-integration").as_deref(), Some("off"));
        assert_eq!(key_line(&home, "agent-hooks").as_deref(), Some("off"));
        assert_eq!(outcome.unnoticed, outcome.retired);
        assert!(outcome.carried_off, "the one-time \"they stay off\" notice");
        assert!(!retire_now(&home).carried_off, "it is said once");
    }

    /// Only a carried-over `off` earns the "they stay off" notice.
    #[test]
    fn a_carried_over_list_is_not_off() {
        let (_dir, home) = cursor_home(Some("agent-hooks = claude, cursor"));
        assert!(!retire_now(&home).carried_off);
        let (_dir, home) = cursor_home(Some("agent-integration = off"));
        assert!(!retire_now(&home).carried_off, "nothing was carried over");
    }

    /// A deferred retire still owes this machine the notice of a retire
    /// the local session's own start already did.
    #[test]
    fn a_deferred_retire_reports_the_sessions_unannounced_retire() {
        let (_dir, home) = cursor_home(Some("agent-hooks = off"));
        let done = retire_now(&home);
        assert!(!done.unnoticed.is_empty());
        let deferred = retire::retire(&home, Guard::PERMITTED, true).unwrap();
        assert!(deferred.deferred);
        assert_eq!(deferred.unnoticed, done.unnoticed);
        retire::mark_noticed(&home, &deferred.unnoticed).unwrap();
        assert!(retire::retire(&home, Guard::PERMITTED, true)
            .unwrap()
            .unnoticed
            .is_empty());
    }

    /// The card's Apply and `agent set` say which agents are on in
    /// `agent-integration`, which is what the tab environment reads, and
    /// keep `agent-hooks` at `off`, so no older build wires a file again.
    #[test]
    fn set_hooks_writes_the_switches_and_an_off_shadow() {
        let (_dir, home) = cursor_home(Some("agent-integration = -opencode"));
        retire_now(&home);
        let read = |home: &Home| {
            let text = std::fs::read_to_string(home.config_path()).unwrap();
            let switches = roost_ui_model::config::AgentSwitches::read(&text);
            ALL_AGENTS
                .into_iter()
                .filter(|agent| switches.on(*agent))
                .collect::<Vec<_>>()
        };

        ensure::set_hooks(
            &home,
            &allow(&[Agent::Claude, Agent::Opencode]),
            Guard::PERMITTED,
        )
        .unwrap();
        assert_eq!(read(&home), [Agent::Claude, Agent::Opencode]);
        assert_eq!(key_line(&home, "agent-hooks").as_deref(), Some("off"));

        ensure::set_hooks(
            &home,
            &allow(&[Agent::Codex, Agent::Cursor]),
            Guard::PERMITTED,
        )
        .unwrap();
        assert_eq!(read(&home), [Agent::Codex]);
        assert_eq!(key_line(&home, "agent-hooks").as_deref(), Some("off"));
        assert!(!cursor::hooks_path(&home).exists());

        ensure::set_hooks(&home, &ensure::Mode::Off, Guard::PERMITTED).unwrap();
        assert!(read(&home).is_empty());
        assert_eq!(key_line(&home, "agent-integration").as_deref(), Some("off"));
    }

    /// A deferral does nothing, so an unreadable tombstone file costs only
    /// its notice, never an error the UI would surface.
    #[test]
    fn a_deferred_retire_never_fails_on_an_unreadable_notice() {
        let (_dir, home) = cursor_home(Some("agent-hooks = off"));
        std::fs::create_dir_all(retire::tombstone_path(&home)).unwrap();
        let outcome = retire::retire(&home, Guard::PERMITTED, true).unwrap();
        assert!(outcome.deferred);
        assert!(outcome.unnoticed.is_empty());
    }

    /// An older session still serves this machine: nothing moves.
    #[test]
    fn a_deferred_retire_touches_nothing() {
        let (dir, home) = fixture("all");
        wire_all(&home);
        let before = snapshot(dir.path());
        let outcome = retire::retire(&home, Guard::PERMITTED, true).unwrap();
        assert!(outcome.deferred);
        assert_eq!(snapshot(dir.path()), before);
    }

    #[test]
    fn the_test_fence_holds_for_the_retire() {
        let (dir, home) = fixture("all");
        wire_all(&home);
        let before = snapshot(dir.path());
        let jailed = Guard {
            test_mode: true,
            forced: false,
        };
        assert!(matches!(
            retire::retire(&home, jailed, false).unwrap_err(),
            crate::InstallError::TestModeRefused
        ));
        assert_eq!(snapshot(dir.path()), before);
    }

    /// An exact entry put back after the retire (a synced dotfile) is
    /// reported, and the retire does not chase it.
    #[test]
    fn an_entry_that_comes_back_is_reported_not_removed() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home::rooted(dir.path());
        write_claude(
            &home,
            vec![("Stop", vec![group(vec![handler(Agent::Claude, 10)])])],
        );
        let wired = claude_text(&home);
        retire_now(&home);
        assert_ne!(claude_text(&home), wired);
        let tombstones = retire::load(&home).unwrap();
        assert!(!retire::came_back(&home, Agent::Claude, &tombstones));

        std::fs::write(claude::settings_path(&home), &wired).unwrap();
        assert!(retire::came_back(&home, Agent::Claude, &tombstones));
        retire_now(&home);
        assert_eq!(
            claude_text(&home),
            wired,
            "the retire chased a synced entry"
        );
        let status = ensure::status(&home, &all()).unwrap();
        assert!(row(&status, Agent::Claude).came_back);
    }

    /// Backups are capped per original file.
    #[test]
    fn backups_keep_the_last_three_per_file() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home::rooted(dir.path());
        let path = write_claude(
            &home,
            vec![("Stop", vec![group(vec![handler(Agent::Claude, 10)])])],
        );
        let wired = String::from_utf8(std::fs::read(&path).unwrap()).unwrap();
        for i in 0..5 {
            std::fs::write(&path, wired.replace("opus", &format!("opus-{i}"))).unwrap();
            std::fs::remove_file(retire::tombstone_path(&home)).ok();
            retire_now(&home);
        }
        let files: Vec<_> = std::fs::read_dir(retire::backups_dir(&home).join("claude"))
            .unwrap()
            .collect();
        assert_eq!(files.len(), 3);
        let index: Vec<retire::BackupEntry> = serde_json::from_slice(
            &std::fs::read(retire::backups_dir(&home).join("index.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(index.len(), 3);
        // The file as it was before any retire is never pruned.
        let first = std::fs::read_to_string(&index[0].backup).unwrap();
        assert!(first.contains("opus-0"), "{first}");
        let last = std::fs::read_to_string(&index[2].backup).unwrap();
        assert!(last.contains("opus-4"), "{last}");
    }

    /// After a retire, switching agents on writes no agent's file.
    #[test]
    fn switching_on_never_rewires_a_retired_agent() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home::rooted(dir.path());
        let settings = write_claude(&home, vec![]);
        std::fs::create_dir_all(home.agent_dir(Agent::Codex)).unwrap();
        retire_now(&home);
        let before = user_files(dir.path());

        ensure::set_hooks(&home, &all(), Guard::PERMITTED).unwrap();

        assert_eq!(user_files(dir.path()), before, "{}", claude_text(&home));
        assert!(!std::fs::read_to_string(settings)
            .unwrap()
            .contains("ROOST_AGENT_HOOK"));
    }

    /// Finding: a `config.conf` that cannot take the carry-over must not
    /// cost the tombstones, or every launch removes the entries again
    /// with a fresh backup.
    #[test]
    fn a_key_write_that_fails_keeps_the_tombstones() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let ro = dir.path().join("ro");
        std::fs::create_dir_all(&ro).unwrap();
        let config = ro.join("config.conf");
        std::fs::write(&config, "agent-hooks = claude\n").unwrap();
        std::fs::write(ro.join("config.lock"), "").unwrap();
        let config_env = config.display().to_string();
        let home = Home::resolve(dir.path(), |key| {
            (key == "ROOST_CONFIG").then(|| config_env.clone())
        });
        let settings = write_claude(
            &home,
            vec![("Stop", vec![group(vec![handler(Agent::Claude, 10)])])],
        );
        std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o555)).unwrap();
        if std::fs::write(ro.join("probe"), "").is_ok() {
            return; // root ignores the mode; nothing to prove here
        }

        let first = retire_now(&home);
        assert!(first.key_error.is_some(), "the key write did not fail");
        assert_eq!(first.retired, [Agent::Claude]);
        assert!(retire::load(&home).unwrap()["claude"].finished());
        let cleaned = std::fs::read(&settings).unwrap();

        let second = retire_now(&home);
        assert!(second.retired.is_empty(), "the retire ran again");
        let backups = std::fs::read_dir(retire::backups_dir(&home).join("claude"))
            .unwrap()
            .count();
        assert_eq!(backups, 1);
        assert_eq!(std::fs::read(&settings).unwrap(), cleaned);
        std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn a_leftover_says_which_file_and_event() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home::rooted(dir.path());
        write_claude(
            &home,
            vec![("Stop", vec![group(vec![handler(Agent::Claude, 30)])])],
        );
        let outcome = retire_now(&home);
        assert_eq!(
            outcome.leftovers,
            vec![(
                Agent::Claude,
                Leftover {
                    file: claude::settings_path(&home).display().to_string(),
                    event: Some("Stop".to_string()),
                    reason: LeftoverReason::Edited,
                }
            )]
        );
    }
}
