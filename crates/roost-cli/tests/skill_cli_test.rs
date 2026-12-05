//! `roostctl skill …` as a process: exit codes, the streams each answer
//! goes to, and the JSON keys. Each run gets a throwaway `HOME` and
//! working directory and an otherwise empty environment, so nothing here
//! reads or writes the real home or reaches a running Roost.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;

struct World {
    _scratch: tempfile::TempDir,
    home: PathBuf,
    cwd: PathBuf,
}

impl World {
    fn new() -> Self {
        let scratch = tempfile::tempdir().expect("scratch");
        let root = std::fs::canonicalize(scratch.path()).expect("resolve");
        let home = root.join("home");
        let cwd = root.join("repo");
        std::fs::create_dir_all(&home).expect("home");
        std::fs::create_dir_all(&cwd).expect("repo");
        World {
            _scratch: scratch,
            home,
            cwd,
        }
    }

    fn roostctl(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_roostctl"))
            .args(args)
            .current_dir(&self.cwd)
            .env_clear()
            .env("HOME", &self.home)
            .output()
            .expect("run roostctl")
    }
}

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).expect("UTF-8 stdout")
}

fn stderr(output: &Output) -> String {
    String::from_utf8(output.stderr.clone()).expect("UTF-8 stderr")
}

fn json(text: &str) -> Value {
    serde_json::from_str(text).unwrap_or_else(|e| panic!("not one JSON document ({e}): {text}"))
}

fn assert_exit(output: &Output, code: i32) {
    assert_eq!(
        output.status.code(),
        Some(code),
        "stdout: {}\nstderr: {}",
        stdout(output),
        stderr(output)
    );
}

/// A `--json` failure: nothing on stdout, the envelope on stderr.
fn json_error(output: &Output, code: &str) -> String {
    assert!(output.stdout.is_empty(), "stdout: {}", stdout(output));
    let envelope = json(&stderr(output));
    assert_eq!(envelope["error"]["code"], code, "{envelope}");
    envelope["error"]["message"]
        .as_str()
        .expect("a message")
        .to_string()
}

fn keys(value: &Value) -> Vec<&str> {
    let mut keys: Vec<&str> = value
        .as_object()
        .expect("an object")
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    keys
}

fn skill_md() -> Vec<u8> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../skills/roost/SKILL.md");
    std::fs::read(path).expect("skills/roost/SKILL.md")
}

#[test]
fn bare_skill_prints_help_and_exits_0() {
    let world = World::new();
    let output = world.roostctl(&["skill"]);
    assert_exit(&output, 0);
    let help = stdout(&output);
    assert!(help.contains("Usage: roostctl skill"), "{help}");
    assert!(help.contains("show"), "{help}");
    assert!(help.contains("install"), "{help}");
    assert!(output.stderr.is_empty(), "{}", stderr(&output));
}

#[test]
fn bare_skill_with_json_is_usage_pointing_at_skill_show() {
    let world = World::new();
    let output = world.roostctl(&["skill", "--json"]);
    assert_exit(&output, 2);
    let message = json_error(&output, "usage");
    assert!(message.contains("skill show --json"), "{message}");
}

#[test]
fn an_unknown_skill_verb_is_usage_and_never_echoed() {
    let world = World::new();
    let output = world.roostctl(&["skill", "frobnicate"]);
    assert_exit(&output, 2);
    assert!(output.stdout.is_empty());
    let text = stderr(&output);
    assert!(text.starts_with("roostctl: usage: "), "{text}");
    assert!(!text.contains("frobnicate"), "{text}");

    let output = world.roostctl(&["skill", "frobnicate", "--json"]);
    assert_exit(&output, 2);
    let message = json_error(&output, "usage");
    assert!(!message.contains("frobnicate"), "{message}");
}

#[test]
fn skill_show_prints_skill_md_byte_for_byte() {
    let world = World::new();
    let output = world.roostctl(&["skill", "show"]);
    assert_exit(&output, 0);
    assert!(output.stdout == skill_md(), "not SKILL.md byte for byte");

    let output = world.roostctl(&["skill", "show", "--json"]);
    assert_exit(&output, 0);
    let document = json(&stdout(&output));
    assert_eq!(keys(&document), ["content", "format", "topic"]);
    assert_eq!(document["topic"], "roost");
    assert_eq!(document["format"], "markdown");
    assert_eq!(
        document["content"].as_str().map(str::as_bytes),
        Some(&skill_md()[..])
    );
}

#[test]
fn skill_show_of_an_unknown_reference_is_usage() {
    let world = World::new();
    let output = world.roostctl(&["skill", "show", "no-such-reference", "--json"]);
    assert_exit(&output, 2);
    let message = json_error(&output, "usage");
    assert!(!message.contains("no-such-reference"), "{message}");
}

#[test]
fn claude_with_no_claude_is_usage() {
    let world = World::new();
    let output = world.roostctl(&["skill", "install", "--claude", "--no-claude", "--json"]);
    assert_exit(&output, 2);
    json_error(&output, "usage");
    assert!(!world.home.join(".agents").exists());
}

#[test]
fn install_then_reinstall_reports_installed_then_unchanged() {
    let world = World::new();
    std::fs::create_dir(world.home.join(".claude")).expect("Claude Code's directory");
    let output = world.roostctl(&["skill", "install", "--json"]);
    assert_exit(&output, 0);
    let first = json(&stdout(&output));
    assert_eq!(
        keys(&first),
        ["dir", "files", "link", "scope", "skill", "status", "target", "version"]
    );
    assert_eq!(first["skill"], "roost");
    assert_eq!(first["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(first["scope"], "user");
    assert_eq!(first["status"], "installed");
    let dir = world.home.join(".agents/skills/roost");
    let link = world.home.join(".claude/skills/roost");
    assert_eq!(first["dir"], dir.to_str().expect("UTF-8"));
    assert_eq!(first["link"], link.to_str().expect("UTF-8"));
    assert_eq!(first["target"], "../../.agents/skills/roost");
    assert!(first["files"]
        .as_array()
        .expect("files")
        .contains(&Value::from("SKILL.md")));
    assert_eq!(
        std::fs::read(dir.join("SKILL.md")).expect("SKILL.md"),
        skill_md()
    );
    assert!(dir.join(".roostctl-managed").is_file());
    assert_eq!(
        std::fs::read_link(&link).expect("a link"),
        Path::new("../../.agents/skills/roost")
    );

    let output = world.roostctl(&["skill", "install", "--json"]);
    assert_exit(&output, 0);
    let second = json(&stdout(&output));
    assert_eq!(second["status"], "unchanged");
    assert_eq!(second["target"], "../../.agents/skills/roost");

    let output = world.roostctl(&["skill", "install"]);
    assert_exit(&output, 0);
    let text = stdout(&output);
    assert!(
        text.starts_with("roost skill unchanged (user scope)\n"),
        "{text}"
    );
}

#[test]
fn project_installs_into_the_working_directory_with_no_link() {
    let world = World::new();
    let output = world.roostctl(&["skill", "install", "--project", "--json"]);
    assert_exit(&output, 0);
    let result = json(&stdout(&output));
    assert_eq!(
        keys(&result),
        ["dir", "files", "scope", "skill", "status", "version"]
    );
    assert_eq!(result["scope"], "project");
    assert_eq!(result["status"], "installed");
    let dir = world.cwd.join(".agents/skills/roost");
    assert_eq!(result["dir"], dir.to_str().expect("UTF-8"));
    assert!(dir.join("SKILL.md").is_file());
    assert!(!world.cwd.join(".claude").exists());
    assert!(!world.home.join(".agents").exists());
}

#[test]
fn an_unmanaged_skill_directory_is_refused_with_exit_1() {
    let world = World::new();
    let dir = world.home.join(".agents/skills/roost");
    std::fs::create_dir_all(&dir).expect("dir");
    std::fs::write(dir.join("SKILL.md"), "hand-written").expect("file");

    let output = world.roostctl(&["skill", "install", "--json"]);
    assert_exit(&output, 1);
    let message = json_error(&output, "failed");
    assert!(message.contains("--force"), "{message}");
    assert_eq!(
        std::fs::read_to_string(dir.join("SKILL.md")).expect("untouched"),
        "hand-written"
    );

    let output = world.roostctl(&["skill", "install", "--force", "--json"]);
    assert_exit(&output, 0);
    assert_eq!(json(&stdout(&output))["status"], "updated");
}

#[test]
fn a_home_without_claude_code_gets_no_link_and_a_note() {
    let world = World::new();
    let output = world.roostctl(&["skill", "install", "--json"]);
    assert_exit(&output, 0);
    let result = json(&stdout(&output));
    assert_eq!(
        keys(&result),
        ["dir", "files", "note", "scope", "skill", "status", "version"]
    );
    assert_eq!(result["status"], "installed");
    assert!(
        result["note"]
            .as_str()
            .is_some_and(|note| note.contains("--claude")),
        "{result}"
    );
    assert!(!world.home.join(".claude").exists());

    let output = world.roostctl(&["skill", "install"]);
    assert_exit(&output, 0);
    assert!(
        stderr(&output).starts_with("roostctl: note: "),
        "{}",
        stderr(&output)
    );
    assert!(!world.home.join(".claude").exists());

    let output = world.roostctl(&["skill", "install", "--claude", "--json"]);
    assert_exit(&output, 0);
    let result = json(&stdout(&output));
    assert_eq!(result["target"], "../../.agents/skills/roost");
    assert!(world.home.join(".claude/skills/roost").is_dir());
}
