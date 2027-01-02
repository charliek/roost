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
fn reinstall_refreshes_an_older_managed_copy_and_its_references() {
    let world = World::new();
    let dir = world.home.join(".agents/skills/roost");
    let reference = "references/orchestrating-agents.md";
    std::fs::create_dir_all(dir.join("references")).expect("old install");
    std::fs::write(dir.join("SKILL.md"), "old skill").expect("skill");
    std::fs::write(dir.join(reference), "old reference").expect("reference");
    std::fs::write(
        dir.join(".roostctl-managed"),
        format!("managed by roostctl skill install (0.1.0)\nSKILL.md\n{reference}\n"),
    )
    .expect("marker");

    let output = world.roostctl(&["skill", "install", "--json"]);
    assert_exit(&output, 0);
    assert_eq!(json(&stdout(&output))["status"], "updated");
    let linked = world.home.join(".claude/skills/roost");
    assert_eq!(
        std::fs::read(linked.join("SKILL.md")).expect("skill"),
        skill_md()
    );
    let shown = world.roostctl(&["skill", "show", "orchestrating-agents"]);
    assert_exit(&shown, 0);
    assert_eq!(
        std::fs::read(linked.join(reference)).expect("reference"),
        shown.stdout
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
fn adding_the_link_upgrades_a_standalone_install_without_rewriting_the_skill() {
    use std::os::unix::fs::MetadataExt;

    let world = World::new();
    let output = world.roostctl(&["skill", "install", "--no-claude", "--json"]);
    assert_exit(&output, 0);
    let result = json(&stdout(&output));
    assert_eq!(
        keys(&result),
        ["dir", "files", "scope", "skill", "status", "version"]
    );
    assert_eq!(result["status"], "installed");
    assert!(!world.home.join(".claude").exists());
    let dir = world.home.join(".agents/skills/roost");
    let inode = dir.metadata().expect("installed directory").ino();

    let output = world.roostctl(&["skill", "install", "--json"]);
    assert_exit(&output, 0);
    let result = json(&stdout(&output));
    assert_eq!(result["status"], "updated");
    assert_eq!(result["target"], "../../.agents/skills/roost");
    assert_eq!(
        world
            .home
            .join(".claude/skills/roost")
            .metadata()
            .expect("link")
            .ino(),
        inode
    );
}

#[test]
fn the_skill_link_alone_does_not_report_claude_code_as_installed() {
    let world = World::new();
    let output = world.roostctl(&["skill", "install"]);
    assert_exit(&output, 0);
    let claude_present = || {
        let output = world.roostctl(&["agent", "status", "--json"]);
        assert_exit(&output, 0);
        let rows = json(&stdout(&output));
        let claude = rows
            .as_array()
            .expect("rows")
            .iter()
            .find(|row| row["agent"] == "claude")
            .expect("Claude row");
        claude["present"].as_bool().expect("present")
    };
    assert!(world.home.join(".claude/skills/roost").is_symlink());
    assert!(!claude_present());
    std::fs::write(world.home.join(".claude/settings.json"), "{}").expect("settings");
    assert!(claude_present());
}

#[test]
fn a_marketplace_install_gets_the_duplicate_skill_advisory() {
    let world = World::new();
    let claude = world.home.join(".claude");
    std::fs::create_dir(&claude).expect("Claude config");
    std::fs::write(
        claude.join("settings.json"),
        r#"{"enabledPlugins":{"roost@roost":true}}"#,
    )
    .expect("settings");

    let output = world.roostctl(&["skill", "install", "--json"]);
    assert_exit(&output, 0);
    assert!(output.stderr.is_empty());
    let result = json(&stdout(&output));
    let note = result["note"].as_str().expect("plugin advisory");
    assert!(note.contains("roost:roost") && note.contains("--no-claude"));
    assert!(claude.join("skills/roost").is_symlink());

    let output = world.roostctl(&["skill", "install"]);
    assert_exit(&output, 0);
    assert_eq!(stderr(&output), format!("roostctl: note: {note}\n"));
}

/// `skill <verb> --json`, and its one entry in `skills`.
fn skill_entry(world: &World, verb: &str, flags: &[&str]) -> (Value, Value) {
    let output = world.roostctl(&[&["skill", verb, "--json"][..], flags].concat());
    assert_exit(&output, 0);
    assert!(output.stderr.is_empty(), "{}", stderr(&output));
    let result = json(&stdout(&output));
    assert_eq!(result["cli"], "roostctl");
    assert_eq!(result["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(result["skills"].as_array().expect("skills").len(), 1);
    let entry = result["skills"][0].clone();
    assert_eq!(entry["skill"], "roost");
    (result, entry)
}

fn refuses_uninstall(world: &World, flags: &[&str], why: &str) {
    let output = world.roostctl(&[&["skill", "uninstall", "--json"][..], flags].concat());
    assert_exit(&output, 1);
    let message = json_error(&output, "failed");
    assert!(message.contains(why), "{message}");
}

#[test]
fn status_tells_edited_from_outdated() {
    let world = World::new();
    let states = |edited: Value, outdated: bool| {
        let (_, entry) = skill_entry(&world, "status", &[]);
        assert_eq!(entry["state"], "managed");
        assert_eq!(
            (&entry["edited"], &entry["outdated"]),
            (&edited, &Value::from(outdated))
        );
        entry
    };
    let (report, entry) = skill_entry(&world, "status", &[]);
    assert_eq!(
        keys(&report),
        ["cli", "remove", "scope", "skills", "update", "version"]
    );
    assert_eq!(keys(&entry), ["dir", "skill", "state"]);
    assert_eq!(entry["state"], "missing");
    assert_eq!(report["scope"], "user");
    assert_eq!(
        report["update"],
        Value::from(vec!["roostctl", "skill", "install"])
    );
    assert_eq!(
        report["remove"],
        Value::from(vec!["roostctl", "skill", "uninstall"])
    );
    assert!(!world.home.join(".agents").exists());

    let installed = json(&stdout(&world.roostctl(&["skill", "install", "--json"])));
    let entry = states(false.into(), false);
    for field in ["dir", "link"] {
        assert_eq!(entry[field], installed[field]);
    }
    assert_eq!(entry["installed_version"], installed["version"]);

    let dir = world.home.join(".agents/skills/roost");
    let (file, marker) = (dir.join("SKILL.md"), dir.join(".roostctl-managed"));
    std::fs::write(&file, "mine").expect("edit");
    states(true.into(), false);
    let output = world.roostctl(&["skill", "status"]);
    assert_exit(&output, 0);
    assert!(stdout(&output).contains(", edited\n"));
    std::fs::remove_file(&file).expect("remove");
    states(true.into(), false);
    std::fs::write(&file, skill_md()).expect("undo");
    std::fs::write(dir.join("mine"), "").expect("add");
    states(true.into(), false);
    std::fs::remove_file(dir.join("mine")).expect("undo");
    states(false.into(), false);

    // Another version's files, as it wrote them.
    std::fs::remove_dir_all(&dir).expect("remove");
    std::fs::create_dir_all(dir.join("references")).expect("older copy");
    std::fs::write(&file, "hello\n").expect("skill");
    std::fs::write(dir.join("references/a.md"), "world\n").expect("reference");
    let older = "managed by roostctl skill install (0.0.1)\nSKILL.md\nreferences/a.md\n";
    let sum = "fbd45a481ea0fd73ae4a10f6ad7ecec299c21f96c1cd2a0f27bdb5cf9bfaa297";
    std::fs::write(&marker, format!("{older}files sha256 ({sum})\n")).expect("marker");
    assert_eq!(states(false.into(), true)["installed_version"], "0.0.1");

    // A marker from before the fingerprint.
    std::fs::write(&marker, older).expect("marker");
    states(Value::Null, true);

    std::fs::remove_file(world.home.join(".claude/skills/roost")).expect("unlink");
    let (report, entry) = skill_entry(&world, "status", &[]);
    assert!(entry.get("link").is_none());
    assert_eq!(report["update"][3], "--no-claude");
    std::fs::remove_file(&marker).expect("remove");
    let (_, entry) = skill_entry(&world, "status", &[]);
    assert_eq!(entry["state"], "unmanaged");
    assert!(entry.get("edited").is_none());
}

#[test]
fn project_status_and_uninstall_stay_in_the_project() {
    let world = World::new();
    let install = |flags: &[&str]| {
        assert_exit(
            &world.roostctl(&[&["skill", "install"][..], flags].concat()),
            0,
        );
    };
    let dir = world.cwd.join(".agents/skills/roost");
    install(&["--project", "--claude"]);
    let (report, _) = skill_entry(&world, "status", &["--project"]);
    assert_eq!(report["scope"], "project");
    assert_eq!(
        report["update"],
        Value::from(vec![
            "roostctl",
            "skill",
            "install",
            "--project",
            "--claude"
        ])
    );
    assert_eq!(report["remove"][3], "--project");
    let (_, gone) = skill_entry(&world, "uninstall", &["--project"]);
    assert_eq!(gone["status"], "removed");
    assert!(!dir.exists());
    assert!(std::fs::symlink_metadata(world.cwd.join(".claude/skills/roost")).is_err());

    // Without the link, install never looks at .claude. Neither may these
    // fail on it, nor follow it out of the project.
    std::fs::remove_dir_all(world.cwd.join(".claude")).expect("remove");
    let outside = world.home.join("outside");
    std::fs::create_dir_all(outside.join("skills")).expect("outside");
    let theirs = outside.join("skills/roost");
    std::os::unix::fs::symlink(&dir, &theirs).expect("their link");
    std::os::unix::fs::symlink(&outside, world.cwd.join(".claude")).expect("link");
    install(&["--project"]);
    let (_, entry) = skill_entry(&world, "status", &["--project"]);
    assert_eq!(entry["state"], "managed");
    assert!(entry.get("link").is_none());
    skill_entry(&world, "uninstall", &["--project"]);
    assert!(!dir.exists() && theirs.is_symlink());
}

#[test]
fn uninstall_removes_only_what_roostctl_wrote() {
    let world = World::new();
    let install = |flags: &[&str]| {
        assert_exit(
            &world.roostctl(&[&["skill", "install"][..], flags].concat()),
            0,
        );
    };
    let dir = world.home.join(".agents/skills/roost");
    let link = world.home.join(".claude/skills/roost");
    let gone = |flags: &[&str], status: &str| {
        let (_, entry) = skill_entry(&world, "uninstall", flags);
        assert_eq!(entry["status"], status);
        assert!(std::fs::symlink_metadata(&dir).is_err());
        for root in [".agents", ".claude"] {
            if let Ok(left) = std::fs::read_dir(world.home.join(root)) {
                assert_eq!(left.count(), 1, "only skills in {root}");
            }
        }
        entry
    };
    gone(&[], "absent");
    assert!(!world.home.join(".agents").exists());

    install(&[]);
    assert_eq!(gone(&[], "removed")["link"], link.to_str().expect("UTF-8"));
    assert!(std::fs::symlink_metadata(&link).is_err());

    // A link to where the copy was is still ours. One that leads elsewhere
    // is not.
    install(&[]);
    std::fs::remove_dir_all(&dir).expect("remove");
    assert_eq!(gone(&[], "removed")["link"], link.to_str().expect("UTF-8"));
    install(&["--no-claude"]);
    std::os::unix::fs::symlink(&world.home, &link).expect("foreign link");
    assert!(gone(&[], "removed").get("link").is_none());
    assert_eq!(std::fs::read_link(&link).expect("kept"), world.home);
    std::fs::remove_file(&link).expect("remove");

    install(&[]);
    let file = dir.join("SKILL.md");
    std::fs::write(&file, "mine").expect("edit");
    refuses_uninstall(&world, &[], "was edited");
    assert_eq!(
        std::fs::read_to_string(link.join("SKILL.md")).expect("kept"),
        "mine"
    );
    std::fs::write(
        dir.join(".roostctl-managed"),
        "managed by roostctl skill install (0.0.1)\nSKILL.md\n",
    )
    .expect("marker");
    refuses_uninstall(&world, &[], "may have been edited");
    gone(&["--force"], "removed");

    // With --force, a file that can't be read is no reason to keep the copy.
    install(&[]);
    let locked = dir.join("locked");
    std::fs::write(&locked, "").expect("locked");
    let nobody = std::os::unix::fs::PermissionsExt::from_mode(0o000);
    std::fs::set_permissions(&locked, nobody).expect("locked");
    refuses_uninstall(&world, &[], "");
    gone(&["--force"], "removed");

    std::fs::create_dir_all(&dir).expect("their skill");
    std::fs::write(&file, "theirs").expect("their skill");
    for flags in [&[][..], &["--force"]] {
        refuses_uninstall(&world, flags, "not written by roostctl");
    }
    assert_eq!(std::fs::read_to_string(&file).expect("kept"), "theirs");
}
