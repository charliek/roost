//! `roostctl skill status` and `roostctl skill uninstall`: what is
//! installed, whether it was edited or is outdated, and removing it. The
//! JSON and the fingerprint follow the shared `cli-skills` convention
//! (charliek/agent-skills, `skills/cli-skills`, section 3), which other
//! programs read, so neither changes here alone.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use roost_agent_install::skill_files::SKILL_NAME;
use serde::Serialize;
use sha2::{Digest, Sha256};

use super::{
    check_parents, failed, io_failed, lossy, marker_files, marker_version, names_slot, places,
    read_regular, same_dir, shell_word, with_env, Aside, Entries, Env, Places, FINDER_FILE, MARKER,
    MARKER_CAP,
};
use crate::error::CliError;

const CLI: &str = "roostctl";
const FINGERPRINT_HEAD: &str = "files sha256 (";
/// No file that an install writes is near this large.
const FILE_CAP: u64 = 4 << 20;

#[derive(clap::Args, Debug, Clone, Default)]
pub struct StatusArgs {
    /// Look at `./.agents/skills/roost/` in the current directory instead
    /// of your home.
    #[arg(long)]
    pub project: bool,
}

#[derive(clap::Args, Debug, Clone, Default)]
pub struct UninstallArgs {
    /// Remove `./.agents/skills/roost/` in the current directory and the
    /// `./.claude/skills/roost` link to it instead of those in your home.
    #[arg(long)]
    pub project: bool,
    /// Remove the copy even if it was edited. One that roostctl did not
    /// write stays all the same.
    #[arg(long)]
    pub force: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    /// A directory with roostctl's marker.
    Managed,
    Missing,
    /// Something that roostctl did not write.
    Unmanaged,
}

#[derive(Debug, Serialize)]
pub struct Status {
    cli: &'static str,
    version: String,
    scope: &'static str,
    skills: [Entry; 1],
    update: Vec<&'static str>,
    remove: Vec<&'static str>,
}

#[derive(Debug, Serialize)]
struct Entry {
    skill: &'static str,
    state: State,
    dir: String,
    /// The Claude Code link, when it leads to `dir`.
    #[serde(skip_serializing_if = "Option::is_none")]
    link: Option<String>,
    /// Set when the copy is managed.
    #[serde(flatten)]
    copy: Option<ManagedCopy>,
}

/// A managed copy, next to its marker and to what this binary ships.
#[derive(Debug, PartialEq, Eq, Serialize)]
struct ManagedCopy {
    installed_version: String,
    /// `None`, and null in JSON, when nothing shows what was written.
    edited: Option<bool>,
    /// This binary ships other files than it last wrote.
    outdated: bool,
}

#[derive(Debug, Serialize)]
pub struct Uninstalled {
    cli: &'static str,
    version: String,
    scope: &'static str,
    skills: [Removed; 1],
    #[serde(skip_serializing_if = "Option::is_none")]
    note: Option<String>,
}

#[derive(Debug, Serialize)]
struct Removed {
    skill: &'static str,
    status: &'static str,
    dir: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    link: Option<String>,
}

pub fn run_status(args: &StatusArgs, json: bool) -> Result<i32, CliError> {
    let found = with_env(args.project, claude_config_dir, |env| {
        status(args.project, env)
    })?;
    super::print(&found, json, describe)?;
    Ok(0)
}

pub fn run_uninstall(args: &UninstallArgs, json: bool) -> Result<i32, CliError> {
    let gone = with_env(args.project, claude_config_dir, |env| {
        uninstall(args, env, &|_| Ok(()))
    })?;
    super::print(&gone, json, describe_removal)?;
    super::print_note(json, gone.note.as_deref());
    Ok(0)
}

/// `$CLAUDE_CONFIG_DIR` as these two read it. The install refuses one that
/// is not UTF-8, so it can have made no link there, and the copy can still
/// be looked at and removed.
fn claude_config_dir(_key: &str, value: Option<OsString>) -> Result<Option<String>, CliError> {
    Ok(value.map(|value| value.to_string_lossy().into_owned()))
}

fn describe(status: &Status) -> String {
    let [entry] = &status.skills;
    let Some(copy) = &entry.copy else {
        return match entry.state {
            State::Missing => format!("{SKILL_NAME} skill is not installed at {}\n", entry.dir),
            _ => format!("{} was not written by {CLI}\n", entry.dir),
        };
    };
    let mut text = format!(
        "{SKILL_NAME} skill {} ({} scope)",
        copy.installed_version, status.scope
    );
    if copy.outdated {
        text += ", outdated";
    }
    match copy.edited {
        Some(false) => {}
        Some(true) => text += ", edited",
        None => text += ", possibly edited",
    }
    text += &format!("\n  dir:  {}\n", entry.dir);
    if let Some(link) = &entry.link {
        text += &format!("  link: {link}\n");
    }
    text
}

fn describe_removal(gone: &Uninstalled) -> String {
    let [skill] = &gone.skills;
    if skill.status == "absent" {
        return format!("{SKILL_NAME} skill is not installed at {}\n", skill.dir);
    }
    let mut text = format!(
        "{SKILL_NAME} skill removed ({} scope)\n  dir:  {}\n",
        gone.scope, skill.dir
    );
    if let Some(link) = &skill.link {
        text += &format!("  link: {link}\n");
    }
    text
}

/// The Claude Code link and its target, when that is the skill or where the
/// skill would be. Judged on the target as read, so a link that changes
/// later is never taken for the one that was judged. An install without the link never looks at the Claude Code
/// directory, so nothing there may stand in the way of the copy.
fn our_link(places: &Places, project: bool) -> Option<(&Path, PathBuf)> {
    check_parents(&[&places.claude_root, &places.claude_skills], project).ok()?;
    let (link, skills, canon) = (&places.link, &places.claude_skills, &places.canon);
    let target = fs::read_link(link).ok()?;
    let ours = match fs::symlink_metadata(canon) {
        Ok(_) => same_dir(&skills.join(&target), canon),
        Err(_) => names_slot(&target, skills, canon),
    };
    ours.then_some((link, target))
}

fn status(project: bool, env: &Env<'_>) -> Result<Status, CliError> {
    let places = places(project, env)?;
    check_parents(&[&places.agents_root, &places.agents_skills], project)?;
    let (state, copy) = inspect_copy(&places.canon, env)?;
    let link = our_link(&places, project)
        .filter(|_| state != State::Missing)
        .map(|(link, _)| link);
    let (update, remove) = commands(project, state, link.is_some());
    Ok(Status {
        cli: CLI,
        version: env.version.to_string(),
        scope: places.scope,
        skills: [Entry {
            skill: SKILL_NAME,
            state,
            dir: lossy(&places.canon),
            link: link.map(lossy),
            copy,
        }],
        update,
        remove,
    })
}

/// The commands that bring the copy up to date and take it away. The
/// update leaves the Claude Code link as it is, made or not.
fn commands(project: bool, state: State, linked: bool) -> (Vec<&'static str>, Vec<&'static str>) {
    let mut update = vec![CLI, "skill", "install"];
    let mut remove = vec![CLI, "skill", "uninstall"];
    if project {
        update.push("--project");
        remove.push("--project");
    }
    match (project, linked) {
        (true, true) => update.push("--claude"),
        (false, false) if state != State::Missing => update.push("--no-claude"),
        _ => {}
    }
    (update, remove)
}

/// Check the copy and the link, move both out of the places agents read,
/// check again there, and only then delete what that last look found. Any
/// failure before that puts both back. `moved_from` is for the tests: it is given
/// each destination just moved, and can fail the uninstall there.
fn uninstall(
    args: &UninstallArgs,
    env: &Env<'_>,
    moved_from: &dyn Fn(&Path) -> io::Result<()>,
) -> Result<Uninstalled, CliError> {
    let places = places(args.project, env)?;
    check_parents(&[&places.agents_root, &places.agents_skills], args.project)?;
    let canon = &places.canon;
    let (state, _) = read_marker(canon)?;
    if state != State::Missing {
        check_removable(canon, canon, env, args.force)?;
    }
    let link = our_link(&places, args.project);

    let mut moved: Vec<(Aside, &Path)> = Vec::new();
    let mut checked = None;
    let taken = (|| {
        if state != State::Missing {
            moved.push((take(canon, &places.agents_skills, "old")?, canon));
            moved_from(canon).map_err(|e| failed(e.to_string()))?;
            checked = check_removable(&moved[0].0.path, canon, env, args.force)?;
        }
        if let Some((link, target)) = &link {
            let aside = take(link, &places.claude_skills, "oldlink")?;
            let same = fs::read_link(&aside.path).is_ok_and(|now| now == *target);
            moved.push((aside, link));
            moved_from(link).map_err(|e| failed(e.to_string()))?;
            if !same {
                return Err(failed(format!(
                    "{} changed during the uninstall; run it again",
                    link.display()
                )));
            }
        }
        Ok(())
    })();
    if let Err(error) = taken {
        let problems: Vec<String> = moved
            .iter()
            .rev()
            .filter_map(|(aside, from)| put_back(aside, from).err())
            .collect();
        return Err(if problems.is_empty() {
            error
        } else {
            failed(format!(
                "{}; the rollback failed: {}",
                error.message(),
                problems.join("; ")
            ))
        });
    }

    let leftovers: Vec<String> = moved
        .iter()
        .filter_map(|(aside, from)| {
            let discarded = match &checked {
                Some(entries) if *from == canon.as_path() => aside.discard_checked(entries),
                _ => aside.discard(),
            };
            let error = discarded.err()?;
            Some(format!(
                "what was at {} is still at {} ({error})",
                from.display(),
                aside.holder.display()
            ))
        })
        .collect();
    Ok(Uninstalled {
        cli: CLI,
        version: env.version.to_string(),
        scope: places.scope,
        skills: [Removed {
            skill: SKILL_NAME,
            status: if moved.is_empty() {
                "absent"
            } else {
                "removed"
            },
            dir: lossy(canon),
            link: link.map(|(link, _)| lossy(link)),
        }],
        note: (!leftovers.is_empty()).then(|| leftovers.join("; ")),
    })
}

/// Move `from`, in `skills`, next to the real directory behind `skills`:
/// the same filesystem, and no agent looks there.
fn take(from: &Path, skills: &Path, kind: &str) -> Result<Aside, CliError> {
    let real = fs::canonicalize(skills).map_err(|e| io_failed("cannot resolve", skills, &e))?;
    let parent = real
        .parent()
        .ok_or_else(|| failed(format!("{} has no parent", real.display())))?;
    Aside::take(from, parent, kind)
}

/// Undo a move, unless something new is at `to`: a rename would replace a
/// file or a link there without a word.
fn put_back(aside: &Aside, to: &Path) -> Result<(), String> {
    if fs::symlink_metadata(to).is_ok() {
        return Err(format!(
            "something new is at {}; what was there is at {}",
            to.display(),
            aside.path.display()
        ));
    }
    aside.restore(to)
}

/// An error unless the copy at `at` may be removed. `canon` is where it was
/// installed. Without `force`, returns what is in it, so that no more than
/// that goes. With `force` the marker alone decides, and everything goes,
/// files that cannot be read too.
fn check_removable(
    at: &Path,
    canon: &Path,
    env: &Env<'_>,
    force: bool,
) -> Result<Option<Entries>, CliError> {
    let shown = canon.display();
    let (_, Some(marker)) = read_marker(at)? else {
        return Err(failed(format!(
            "{shown} was not written by {CLI}, so it stays; if nobody needs it, remove it \
             with `rm -r {}`",
            shell_word(canon)
        )));
    };
    if force {
        return Ok(None);
    }
    let tree = read_tree(at).map_err(|e| io_failed("cannot read", at, &e))?;
    let why = match compare(&marker, tree.as_ref(), env).edited {
        Some(false) => return Ok(tree.map(|tree| tree.entries)),
        Some(true) => "was edited",
        None => "may have been edited",
    };
    Err(failed(format!(
        "{shown} {why} since {CLI} wrote it; re-run with --force to remove it"
    )))
}

/// What is at `dir`, and how it compares when it is managed.
fn inspect_copy(dir: &Path, env: &Env<'_>) -> Result<(State, Option<ManagedCopy>), CliError> {
    let (state, marker) = read_marker(dir)?;
    let Some(marker) = marker else {
        return Ok((state, None));
    };
    let tree = read_tree(dir).map_err(|e| io_failed("cannot read", dir, &e))?;
    Ok((state, Some(compare(&marker, tree.as_ref(), env))))
}

/// What is at `dir`, and its marker when it is managed.
fn read_marker(dir: &Path) -> Result<(State, Option<String>), CliError> {
    match fs::symlink_metadata(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok((State::Missing, None)),
        Err(e) => return Err(io_failed("cannot inspect", dir, &e)),
        Ok(meta) if !meta.is_dir() => return Ok((State::Unmanaged, None)),
        Ok(_) => {}
    }
    let path = dir.join(MARKER);
    match fs::symlink_metadata(&path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok((State::Unmanaged, None)),
        Err(e) => return Err(io_failed("cannot inspect", &path, &e)),
        Ok(meta) if !meta.is_file() => return Ok((State::Unmanaged, None)),
        Ok(_) => {}
    }
    let marker =
        read_regular(&path, MARKER_CAP, false).map_err(|e| io_failed("cannot read", &path, &e))?;
    let marker = String::from_utf8(marker).unwrap_or_default();
    // `marker_files` is `None` too when `marker_version` is.
    if marker_files(&marker).is_none() {
        return Ok((State::Unmanaged, None));
    }
    Ok((State::Managed, Some(marker)))
}

/// A managed copy holding `tree`, next to its marker and to what this
/// binary ships.
fn compare(marker: &str, tree: Option<&Tree>, env: &Env<'_>) -> ManagedCopy {
    let now = tree.map(|tree| tree.fingerprint.as_str());
    let ours = shipped(env.files);
    let (edited, outdated) = match marker.lines().find_map(fingerprint_line) {
        Some(wrote) => (Some(now != Some(wrote)), wrote != ours),
        None if now == Some(ours.as_str()) => (Some(false), false),
        None => (None, true),
    };
    ManagedCopy {
        installed_version: marker_version(marker).unwrap_or_default().to_string(),
        edited,
        outdated,
    }
}

/// The marker's last line: the fingerprint of the files written beside it.
pub(super) fn marker_line(files: &[(&str, &str)]) -> String {
    format!("{FINGERPRINT_HEAD}{})\n", shipped(files))
}

/// The fingerprint in a marker's line, when it is the line for it.
pub(super) fn fingerprint_line(line: &str) -> Option<&str> {
    let sum = line.strip_prefix(FINGERPRINT_HEAD)?.strip_suffix(')')?;
    let hex = |b: u8| b.is_ascii_digit() || (b'a'..=b'f').contains(&b);
    (sum.len() == 64 && sum.bytes().all(hex)).then_some(sum)
}

/// The fingerprint of `files` as an install writes them.
fn shipped(files: &[(&str, &str)]) -> String {
    let sums = files
        .iter()
        .map(|(path, text)| (path.to_string(), sha256(text.as_bytes())));
    fingerprint(&sums.collect())
}

fn sha256(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// The SHA-256 of what `sha256sum` prints for the files, in the byte order
/// of their paths. Keys are paths with `/`.
fn fingerprint(sums: &BTreeMap<String, String>) -> String {
    let lines: String = sums
        .iter()
        .map(|(path, sum)| format!("{sum}  {path}\n"))
        .collect();
    sha256(lines.as_bytes())
}

/// What is in a skill directory.
struct Tree {
    fingerprint: String,
    /// Every path in it, the marker too.
    entries: Entries,
}

/// The files in `root`, or `None` when something there is not a plain file
/// that an install could have written.
fn read_tree(root: &Path) -> io::Result<Option<Tree>> {
    let mut entries = Entries::new();
    super::walk(root, Path::new(""), &mut entries)?;
    let mut sums = BTreeMap::new();
    for (rel, kind) in &entries {
        if kind.is_dir() {
            continue;
        }
        let (true, Some(path)) = (kind.is_file(), rel.to_str()) else {
            return Ok(None);
        };
        if path == MARKER || rel.file_name() == Some(FINDER_FILE.as_ref()) {
            continue;
        }
        let file = root.join(rel);
        if fs::symlink_metadata(&file)?.len() > FILE_CAP {
            return Ok(None);
        }
        let bytes = read_regular(&file, FILE_CAP, false)
            .map_err(|e| io::Error::other(format!("{}: {e}", rel.display())))?;
        sums.insert(path.to_string(), sha256(&bytes));
    }
    let fingerprint = fingerprint(&sums);
    Ok(Some(Tree {
        fingerprint,
        entries,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    const FILES: &[(&str, &str)] = &[("SKILL.md", "hello\n"), ("references/a.md", "world\n")];

    fn home() -> (tempfile::TempDir, PathBuf) {
        let scratch = tempfile::tempdir().expect("scratch");
        let home = fs::canonicalize(scratch.path()).expect("resolve");
        (scratch, home)
    }

    fn env(home: &Path) -> Env<'_> {
        Env {
            home: Some(home),
            cwd: None,
            claude_config_dir: None,
            plugin_dirs: None,
            version: "9.9.9",
            files: FILES,
        }
    }

    fn install(env: &Env<'_>) {
        super::super::install(&Default::default(), env, &|_| Ok(())).expect("install");
    }

    fn names(dir: &Path) -> Vec<OsString> {
        let entries = fs::read_dir(dir).expect("read");
        entries.map(|e| e.expect("entry").file_name()).collect()
    }

    /// The vector in the shared convention, so every CLI computes the same
    /// one.
    #[test]
    fn the_fingerprint_matches_the_shared_vector() {
        let vector = "fbd45a481ea0fd73ae4a10f6ad7ecec299c21f96c1cd2a0f27bdb5cf9bfaa297";
        assert_eq!(shipped(FILES), vector);
        let (_scratch, home) = home();
        install(&env(&home));
        let dir = home.join(".agents/skills/roost");
        fs::write(dir.join("references/.DS_Store"), "").expect("finder");
        let found = || {
            let tree = read_tree(&dir).expect("read");
            tree.map(|tree| tree.fingerprint)
        };
        assert_eq!(found().as_deref(), Some(vector));
        let large = dir.join("large");
        let file = fs::File::create(&large).expect("large");
        file.set_len(FILE_CAP + 1).expect("large");
        assert_eq!(found(), None);
        fs::remove_file(large).expect("remove");
        symlink("SKILL.md", dir.join("link")).expect("link");
        assert_eq!(found(), None);
    }

    #[test]
    fn a_failed_uninstall_puts_both_back() {
        let (_scratch, home) = home();
        let env = env(&home);
        install(&env);
        let dir = home.join(".agents/skills/roost");
        let link = home.join(".claude/skills/roost");
        for stop in [&dir, &link] {
            let error = uninstall(&UninstallArgs::default(), &env, &|from| {
                assert!(fs::symlink_metadata(from).is_err());
                if from == stop {
                    return Err(io::Error::other("injected"));
                }
                Ok(())
            });
            assert!(error.expect_err("fails").message().contains("injected"));
            assert!(same_dir(&link, &dir));
            assert_eq!(names(&home.join(".agents")), ["skills"]);
            assert_eq!(names(&home.join(".claude")), ["skills"]);
        }

        // An edit between the first look and the move is seen in the second.
        let edit = |from: &Path| {
            if from == dir {
                let held = names(&home.join(".agents"));
                let held = held.iter().find(|name| *name != "skills").expect("held");
                let file = home.join(".agents").join(held).join("entry/SKILL.md");
                fs::write(file, "mine")?;
            }
            Ok(())
        };
        let error = uninstall(&UninstallArgs::default(), &env, &edit).expect_err("edited");
        assert!(error.message().contains("was edited"), "{error:?}");
        assert_eq!(
            fs::read_to_string(link.join("SKILL.md")).expect("kept"),
            "mine"
        );

        // Something new in the slot is not replaced by the way back.
        let error = uninstall(
            &UninstallArgs {
                force: true,
                ..Default::default()
            },
            &env,
            &|from| {
                fs::write(from, "new")?;
                Err(io::Error::other("injected"))
            },
        );
        let error = error.expect_err("fails");
        assert!(
            error.message().contains("rollback failed: something new"),
            "{error:?}"
        );
        assert_eq!(fs::read_to_string(&dir).expect("new"), "new");
    }

    /// A program with the folder open can add a file after the last look.
    #[test]
    fn a_file_that_came_late_survives_the_uninstall() {
        for late in [false, true] {
            let (_scratch, home) = home();
            let env = env(&home);
            install(&env);
            let dir = home.join(".agents/skills/roost");
            // Neither counts as an edit, so both go with the copy.
            fs::write(dir.join("references/.DS_Store"), "").expect("finder");
            fs::create_dir(dir.join("empty")).expect("empty");
            let holder = || {
                let held = names(&home.join(".agents"));
                let held = held.iter().find(|name| *name != "skills");
                held.map(|name| home.join(".agents").join(name))
            };
            // The link moves after the last look at the copy.
            let gone = uninstall(&UninstallArgs::default(), &env, &|from| {
                if late && from != dir {
                    fs::write(
                        holder().expect("held").join("entry/references/notes"),
                        "keep",
                    )?;
                }
                Ok(())
            })
            .expect("uninstall");
            assert!(fs::symlink_metadata(&dir).is_err());
            let held = holder();
            assert_eq!(held.is_some(), late);
            if let Some(held) = held {
                let notes = held.join("entry/references/notes");
                assert_eq!(fs::read_to_string(notes).expect("kept"), "keep");
                let note = gone.note.expect("note");
                assert!(note.contains(&lossy(&held)), "{note}");
            }
        }
    }

    /// Nor does a link that took a folder's place lead out of the copy.
    #[test]
    fn a_folder_swapped_for_a_link_is_not_followed() {
        let (_scratch, home) = home();
        let env = env(&home);
        install(&env);
        let theirs = home.join("theirs");
        fs::create_dir(&theirs).expect("theirs");
        fs::write(theirs.join("a.md"), "theirs").expect("theirs");
        let dir = home.join(".agents/skills/roost");
        let gone = uninstall(&UninstallArgs::default(), &env, &|from| {
            if from != dir {
                let held = names(&home.join(".agents"));
                let held = held.iter().find(|name| *name != "skills").expect("held");
                let references = home.join(".agents").join(held).join("entry/references");
                fs::remove_dir_all(&references)?;
                symlink(&theirs, references)?;
            }
            Ok(())
        })
        .expect("uninstall");
        assert!(gone.note.is_some());
        assert_eq!(
            fs::read_to_string(theirs.join("a.md")).expect("kept"),
            "theirs"
        );
    }

    #[test]
    fn the_claude_config_dir_is_where_the_link_is_looked_for() {
        let (_scratch, home) = home();
        let env = Env {
            claude_config_dir: Some("elsewhere"),
            ..env(&home)
        };
        install(&env);
        let link = home.join("elsewhere/skills/roost");
        let found = status(false, &env).expect("status");
        assert_eq!(found.skills[0].link, Some(lossy(&link)));
        assert_eq!(found.update, ["roostctl", "skill", "install"]);
        uninstall(&UninstallArgs::default(), &env, &|_| Ok(())).expect("uninstall");
        assert!(fs::symlink_metadata(link).is_err());
    }
}
