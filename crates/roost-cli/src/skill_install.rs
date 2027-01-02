//! `roostctl skill install`: the agent skill written to
//! `~/.agents/skills/roost/`, where Codex, Cursor, Antigravity and craze
//! look, with a per-skill relative link at `<claude dir>/skills/roost`
//! for Claude Code (`~/.claude`, or `$CLAUDE_CONFIG_DIR`). This is the
//! shared `cli-skills` convention, in four phases: check every parent and
//! the overlap of the two destinations, decide who owns each destination,
//! then stage, swap and link with a rollback of both, and last the note
//! about a Roost plugin that already carries the skill. Nothing is written
//! before the first two phases pass.
//!
//! Never dials a UI. Every path derives from one root (`$HOME`, or the
//! working directory under `--project`) handed in through [`Env`].

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};

use roost_agent::Agent;
use roost_agent_install::home::config_dir_env;
use roost_agent_install::skill_files::{SKILL_FILES, SKILL_NAME};
use roost_agent_install::tab_env::CLAUDE_PLUGIN_DIRS;
use roost_agent_install::Home;
use serde::Serialize;

use crate::error::CliError;

pub mod status;

const MARKER: &str = ".roostctl-managed";
/// What macOS Finder leaves in a directory it has shown. Never read and
/// never kept: an install that replaces the copy drops it with the rest.
const FINDER_FILE: &str = ".DS_Store";
const MARKER_HEAD: &str = "managed by roostctl skill install";
const PROBE_CAP: u64 = 1 << 20;
const MARKER_CAP: u64 = 64 << 10;
const PROBED_PLUGIN_DIRS: usize = 32;
const SCRATCH_TRIES: usize = 8;

#[derive(clap::Args, Debug, Clone, Default)]
pub struct Args {
    /// Write only `.agents/skills/roost/`: do not create or touch the
    /// Claude Code link `.claude/skills/roost` (in your home,
    /// `$CLAUDE_CONFIG_DIR/skills/roost` when that is set). Pass it where
    /// Claude Code already loads the skill from the Roost plugin
    /// (`roost:roost`). `$CLAUDE_CONFIG_DIR` is then not read.
    #[arg(long, conflicts_with = "claude")]
    pub no_claude: bool,
    /// Install into `./.agents/skills/roost/` in the current directory
    /// instead of your home. Makes no `./.claude/skills/roost` link unless
    /// `--claude` is also given, and refuses a symlinked `.agents`,
    /// `.claude` or `skills` directory.
    #[arg(long)]
    pub project: bool,
    /// With `--project`, also create the `./.claude/skills/roost` link.
    /// User installs already create the link by default.
    #[arg(long)]
    pub claude: bool,
    /// Replace an unmanaged directory, a file, or a foreign symlink at
    /// either destination. A symlink is replaced itself; what it points
    /// to is never deleted.
    #[arg(long)]
    pub force: bool,
}

/// What the install reads from outside itself.
pub struct Env<'a> {
    pub home: Option<&'a Path>,
    pub cwd: Option<&'a Path>,
    /// `$CLAUDE_CONFIG_DIR`: where Claude Code keeps `skills/` and
    /// `settings.json` in user scope.
    pub claude_config_dir: Option<&'a str>,
    /// `$CLAUDE_CODE_PLUGIN_DIRS`, for the note.
    pub plugin_dirs: Option<&'a OsStr>,
    pub version: &'a str,
    pub files: &'a [(&'a str, &'a str)],
}

/// Paths are rendered lossily so the result always serializes: by the
/// time it is printed the install has already happened.
#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct Installed {
    pub skill: &'static str,
    pub version: String,
    pub scope: &'static str,
    pub status: &'static str,
    pub dir: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    pub files: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

pub fn run(args: &Args, json: bool) -> Result<i32, CliError> {
    let installed = with_env(
        args.project,
        |key, value| claude_config_dir(args, key, value),
        |env| install(args, env, &|_| Ok(())),
    )?;
    print(&installed, json, describe)?;
    print_note(json, installed.note.as_deref());
    Ok(0)
}

/// Hand `work` this process's environment and the files this binary ships.
/// `claude_config_dir` decides what to make of `$CLAUDE_CONFIG_DIR`, given
/// that name and its value.
fn with_env<T>(
    project: bool,
    claude_config_dir: impl FnOnce(&str, Option<OsString>) -> Result<Option<String>, CliError>,
    work: impl FnOnce(&Env<'_>) -> Result<T, CliError>,
) -> Result<T, CliError> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let cwd = if project {
        Some(
            std::env::current_dir()
                .map_err(|e| CliError::Failed(format!("cannot read the working directory: {e}")))?,
        )
    } else {
        None
    };
    let claude_config_dir = config_dir_env(Agent::Claude)
        .map(|key| claude_config_dir(key, std::env::var_os(key)))
        .transpose()?
        .flatten();
    let plugin_dirs = std::env::var_os(CLAUDE_PLUGIN_DIRS);
    work(&Env {
        home: home.as_deref(),
        cwd: cwd.as_deref(),
        claude_config_dir: claude_config_dir.as_deref(),
        plugin_dirs: plugin_dirs.as_deref(),
        version: env!("CARGO_PKG_VERSION"),
        files: SKILL_FILES,
    })
}

fn print<T: Serialize>(result: &T, json: bool, describe: fn(&T) -> String) -> Result<(), CliError> {
    let text = if json {
        serde_json::to_string_pretty(result)
            .map_err(|e| CliError::Failed(format!("encode the result as JSON: {e}")))?
            + "\n"
    } else {
        describe(result)
    };
    crate::stdout::write(text.as_bytes());
    Ok(())
}

/// A note goes to stderr, unless the JSON already carries it.
fn print_note(json: bool, note: Option<&str>) {
    if let (false, Some(note)) = (json, note) {
        let _ = writeln!(io::stderr().lock(), "roostctl: note: {note}");
    }
}

/// `$CLAUDE_CONFIG_DIR` (named `key`) as the install reads it: not at all
/// when no user-scope link can follow from it, and refused when set but
/// not UTF-8 rather than read as unset, which would link into `~/.claude`
/// instead of the directory Claude Code uses.
fn claude_config_dir(
    args: &Args,
    key: &str,
    value: Option<OsString>,
) -> Result<Option<String>, CliError> {
    if args.no_claude || args.project {
        return Ok(None);
    }
    value
        .map(|value| {
            value.into_string().map_err(|_| {
                failed(format!(
                    "{key} is set but is not UTF-8, so the Claude Code directory cannot be found; \
                     re-run with --no-claude to install without the Claude Code link"
                ))
            })
        })
        .transpose()
}

fn describe(installed: &Installed) -> String {
    let count = installed.files.len();
    let mut text = format!(
        "{} skill {} ({} scope)\n  dir:  {} ({count} file{})\n",
        installed.skill,
        installed.status,
        installed.scope,
        installed.dir,
        if count == 1 { "" } else { "s" },
    );
    if let (Some(link), Some(target)) = (&installed.link, &installed.target) {
        text += &format!("  link: {link} -> {target}\n");
    }
    text
}

fn lossy(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// `path` as one shell word, for a command the user is told to run.
fn shell_word(path: &Path) -> String {
    let text = path.to_string_lossy();
    if text
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"/._-~+".contains(&b))
    {
        text.into_owned()
    } else {
        format!("'{}'", text.replace('\'', r"'\''"))
    }
}

fn plugin_note(link: &Path) -> String {
    let loaded = "Claude Code already loads this skill from the Roost plugin as `roost:roost`";
    // A path that is not UTF-8 has no exact spelling to print in a command.
    match link.to_str() {
        Some(_) => format!(
            "{loaded}; remove the duplicate with `rm {}` and pass `--no-claude` next time.",
            shell_word(link)
        ),
        None => format!(
            "{loaded}; remove the duplicate link at {} and pass `--no-claude` next time.",
            link.display()
        ),
    }
}

fn failed(message: String) -> CliError {
    CliError::Failed(message)
}

fn io_failed(what: &str, path: &Path, error: &io::Error) -> CliError {
    failed(format!("{what} {}: {error}", path.display()))
}

fn rename(from: &Path, to: &Path) -> Result<(), String> {
    fs::rename(from, to)
        .map_err(|e| format!("cannot rename {} to {}: {e}", from.display(), to.display()))
}

/// `Ok(replace)` under `--force`, otherwise the refusal.
fn forced<T>(force: bool, replace: T, refusal: &str) -> Result<T, CliError> {
    if force {
        Ok(replace)
    } else {
        Err(failed(format!(
            "{refusal}; re-run with --force to replace it"
        )))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Canon {
    Missing,
    Empty,
    Managed { unchanged: bool },
    Replace,
}

/// Where a test can fail, or meddle with, an install in progress.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    /// The new copy is staged; the skill directory is not yet touched.
    SkillStaged,
    /// The new skill directory is in place; the link is not yet touched.
    SkillPlaced,
    /// What was at the link has been moved aside.
    LinkAside,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Link {
    Missing,
    Keep,
    Replace,
}

enum Inspection {
    Empty,
    Managed { unchanged: bool },
    Unmanaged(String),
}

/// Both destinations and their parents, in one scope.
struct Places {
    scope: &'static str,
    agents_root: PathBuf,
    agents_skills: PathBuf,
    canon: PathBuf,
    claude_root: PathBuf,
    claude_skills: PathBuf,
    link: PathBuf,
}

fn places(project: bool, env: &Env<'_>) -> Result<Places, CliError> {
    let (scope, base) = if project {
        let cwd = env
            .cwd
            .filter(|cwd| cwd.is_absolute())
            .ok_or_else(|| failed("cannot resolve the working directory for --project".into()))?;
        ("project", cwd)
    } else {
        let home = env
            .home
            .filter(|home| home.is_absolute())
            .ok_or_else(|| failed("HOME is not set to an absolute path".into()))?;
        ("user", home)
    };
    let base: PathBuf = base.components().collect();
    let agents_root = base.join(".agents");
    let agents_skills = agents_root.join("skills");
    let claude_root: PathBuf = if project {
        base.join(".claude")
    } else {
        let key = config_dir_env(Agent::Claude);
        Home::resolve(base, |asked| {
            (Some(asked) == key)
                .then(|| env.claude_config_dir.map(str::to_string))
                .flatten()
        })
        .agent_dir(Agent::Claude)
        .components()
        .collect()
    };
    let claude_skills = claude_root.join("skills");
    Ok(Places {
        scope,
        canon: agents_skills.join(SKILL_NAME),
        link: claude_skills.join(SKILL_NAME),
        agents_root,
        agents_skills,
        claude_root,
        claude_skills,
    })
}

/// `run`'s whole effect on disk. `fail_at` is asked at each [`Step`], so
/// a test can fail the install there and watch both destinations roll
/// back.
fn install(
    args: &Args,
    env: &Env<'_>,
    fail_at: &dyn Fn(Step) -> io::Result<()>,
) -> Result<Installed, CliError> {
    if args.claude && args.no_claude {
        return Err(CliError::Usage(
            "--claude and --no-claude cannot be combined".into(),
        ));
    }
    let want_link = if args.project {
        args.claude
    } else {
        !args.no_claude
    };
    let Places {
        scope,
        agents_root,
        agents_skills,
        canon,
        claude_root,
        claude_skills,
        link,
    } = places(args.project, env)?;
    let names: Vec<String> = env.files.iter().map(|(p, _)| p.to_string()).collect();
    let marker = marker_text(env.version, env.files);

    // Phase 1: parents and overlap, before any write.
    check_parents(&[&agents_root, &agents_skills], args.project)?;
    if want_link {
        check_parents(&[&claude_root, &claude_skills], args.project)?;
        if overlaps(&canon, &link)? {
            return Err(failed(format!(
                "{} and {} are the same place or one holds the other; re-run with --no-claude",
                link.display(),
                canon.display()
            )));
        }
    }

    // Phase 2: who owns each destination.
    let canon_state = match fs::symlink_metadata(&canon) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Canon::Missing,
        Err(e) => return Err(io_failed("cannot inspect", &canon, &e)),
        Ok(meta) if meta.file_type().is_symlink() => forced(
            args.force,
            Canon::Replace,
            &format!("{} is a symlink", canon.display()),
        )?,
        Ok(meta) if !meta.is_dir() => forced(
            args.force,
            Canon::Replace,
            &format!("{} exists and is not a directory", canon.display()),
        )?,
        Ok(_) => match inspect(&canon, &marker, env.files) {
            Ok(Inspection::Empty) => Canon::Empty,
            Ok(Inspection::Managed { unchanged }) => Canon::Managed { unchanged },
            Ok(Inspection::Unmanaged(why)) => forced(
                args.force,
                Canon::Replace,
                &format!("{} {why}", canon.display()),
            )?,
            Err(e) => forced(
                args.force,
                Canon::Replace,
                &format!("cannot inspect {}: {e}", canon.display()),
            )?,
        },
    };
    let link_state = if want_link {
        match fs::symlink_metadata(&link) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Link::Missing,
            Err(e) => return Err(io_failed("cannot inspect", &link, &e)),
            Ok(meta) if meta.file_type().is_symlink() => {
                if same_dir(&link, &canon) {
                    Link::Keep
                } else if fs::metadata(&link).is_err() && targets_slot(&link, &canon) {
                    Link::Replace
                } else {
                    let target = fs::read_link(&link).unwrap_or_default();
                    forced(
                        args.force,
                        Link::Replace,
                        &format!("{} is a symlink to {}", link.display(), target.display()),
                    )?
                }
            }
            Ok(meta) if meta.is_dir() => forced(
                args.force,
                Link::Replace,
                &format!("{} is a directory, not a link", link.display()),
            )?,
            Ok(_) => forced(
                args.force,
                Link::Replace,
                &format!("{} is a file, not a link", link.display()),
            )?,
        }
    } else {
        Link::Missing
    };

    let mut note =
        (!args.project && want_link && roost_plugin_loaded(&claude_root, env.plugin_dirs))
            .then(|| plugin_note(&link));
    let result = |status: &'static str, target: Option<PathBuf>, note: Option<String>| Installed {
        skill: SKILL_NAME,
        version: env.version.to_string(),
        scope,
        status,
        dir: lossy(&canon),
        link: want_link.then(|| lossy(&link)),
        target: if want_link {
            target.as_deref().map(lossy)
        } else {
            None
        },
        files: names.clone(),
        note,
    };

    let canon_unchanged = canon_state == (Canon::Managed { unchanged: true });
    if canon_unchanged && (!want_link || link_state == Link::Keep) {
        let target = want_link.then(|| fs::read_link(&link).ok()).flatten();
        return Ok(result("unchanged", target, note));
    }

    // Phase 3: stage, swap, link; roll both back on any failure.
    fs::create_dir_all(&agents_skills)
        .map_err(|e| io_failed("cannot create", &agents_skills, &e))?;
    let mut made_claude_dirs = Made::default();
    if want_link {
        made_claude_dirs = Made::missing(&claude_skills);
        fs::create_dir_all(&claude_skills)
            .map_err(|e| io_failed("cannot create", &claude_skills, &e))?;
    }
    let real_agents_skills = fs::canonicalize(&agents_skills)
        .map_err(|e| io_failed("cannot resolve", &agents_skills, &e))?;
    let stage_parent = real_agents_skills
        .parent()
        .ok_or_else(|| failed(format!("{} has no parent", real_agents_skills.display())))?
        .to_path_buf();

    let mut placed: Option<Option<Aside>> = None;
    if !canon_unchanged {
        let stage = Scratch::dir(&stage_parent, "stage")?;
        write_stage(&stage.path, env.files, &marker)?;
        fail_at(Step::SkillStaged).map_err(|e| failed(e.to_string()))?;
        let backup = match fs::symlink_metadata(&canon) {
            Ok(_) if canon_state == Canon::Missing => {
                return Err(failed(format!(
                    "{} appeared during the install; run it again",
                    canon.display()
                )));
            }
            Ok(_) => {
                let aside = Aside::take(&canon, &stage_parent, "old")?;
                // The pre-flight looked at the directory in place, where
                // anything can still write to it; the moved copy is ours
                // alone, so this second look is the one that counts.
                if !args.force && canon_state != Canon::Replace {
                    let moved_a_dir =
                        fs::symlink_metadata(&aside.path).is_ok_and(|meta| meta.is_dir());
                    let why = match inspect(&aside.path, &marker, env.files) {
                        _ if !moved_a_dir => Some("is no longer a directory".to_string()),
                        Ok(Inspection::Unmanaged(why)) => Some(why),
                        Err(e) => Some(format!("cannot be inspected ({e})")),
                        Ok(_) => None,
                    };
                    if let Some(why) = why {
                        let refusal = format!(
                            "{} changed during the install: it {why}; re-run with --force to \
                             replace it",
                            canon.display()
                        );
                        return Err(match aside.restore(&canon) {
                            Ok(()) => failed(refusal),
                            Err(e) => failed(format!("{refusal}; {e}")),
                        });
                    }
                }
                Some(aside)
            }
            Err(_) => None,
        };
        if let Err(error) = rename(&stage.path, &canon) {
            return Err(failed(match backup.map(|b| b.restore(&canon)) {
                Some(Err(e)) => format!("{error}; {e}"),
                _ => error,
            }));
        }
        stage.keep();
        placed = Some(backup);
    }

    let roll_back = |error: String, link_restore: Option<String>| -> CliError {
        let mut problems: Vec<String> = link_restore.into_iter().collect();
        if let Some(backup) = &placed {
            if let Err(e) = fs::remove_dir_all(&canon) {
                problems.push(format!(
                    "cannot remove the new {}: {e}{}",
                    canon.display(),
                    backup
                        .as_ref()
                        .map(|b| format!("; the previous copy is at {}", b.path.display()))
                        .unwrap_or_default()
                ));
            } else if let Some(backup) = backup {
                if let Err(e) = backup.restore(&canon) {
                    problems.push(e);
                }
            }
        }
        if problems.is_empty() {
            failed(error)
        } else {
            failed(format!(
                "{error}; the rollback failed: {}",
                problems.join("; ")
            ))
        }
    };

    if let Err(e) = fail_at(Step::SkillPlaced) {
        return Err(roll_back(e.to_string(), None));
    }

    let mut link_backup: Option<Aside> = None;
    let mut target: Option<PathBuf> = None;
    if want_link {
        if link_state == Link::Keep && same_dir(&link, &canon) {
            target = fs::read_link(&link).ok();
        } else {
            let made = make_link(
                &canon,
                &link,
                &claude_skills,
                link_state,
                args.force,
                &mut link_backup,
                fail_at,
            );
            match made {
                Ok(made) => target = Some(made),
                Err(error) => {
                    let restore = link_backup.as_ref().and_then(|b| b.restore(&link).err());
                    return Err(roll_back(error, restore));
                }
            }
        }
    }

    // Phase 4: drop the backups, now that both destinations hold. A
    // backup that will not go is named in the note; the install stands.
    let mut leftovers = Vec::new();
    for backup in placed.iter().flatten().chain(link_backup.iter()) {
        if let Err(e) = backup.discard() {
            leftovers.push(format!(
                "the previous copy is still at {} ({e})",
                backup.holder.display()
            ));
        }
    }
    if !leftovers.is_empty() {
        let joined = leftovers.join("; ");
        note = Some(match note {
            Some(note) => format!("{note} {joined}"),
            None => joined,
        });
    }
    made_claude_dirs.keep();
    let fresh = matches!(canon_state, Canon::Missing | Canon::Empty);
    let status = if fresh && (!want_link || link_state == Link::Missing) {
        "installed"
    } else {
        "updated"
    };
    Ok(result(status, target, note))
}

/// Put a relative link to `canon` at `link`, moving whatever is there
/// aside into `backup`, and check it resolves. An `Err` leaves the link
/// slot empty for the caller to restore from `backup`.
fn make_link(
    canon: &Path,
    link: &Path,
    claude_skills: &Path,
    state: Link,
    force: bool,
    backup: &mut Option<Aside>,
    fail_at: &dyn Fn(Step) -> io::Result<()>,
) -> Result<PathBuf, String> {
    let real_parent = fs::canonicalize(claude_skills)
        .map_err(|e| format!("cannot resolve {}: {e}", claude_skills.display()))?;
    let real_canon =
        fs::canonicalize(canon).map_err(|e| format!("cannot resolve {}: {e}", canon.display()))?;
    let target = relative(&real_parent, &real_canon).ok_or_else(|| {
        format!(
            "cannot spell {} relative to {}",
            real_canon.display(),
            real_parent.display()
        )
    })?;
    let stage_parent = real_parent
        .parent()
        .ok_or_else(|| format!("{} has no parent", real_parent.display()))?;
    let tmp = Scratch::link(stage_parent, &target).map_err(|e| e.message().to_string())?;
    if fs::symlink_metadata(link).is_ok() {
        if state == Link::Missing {
            return Err(format!(
                "{} appeared during the install; run it again",
                link.display()
            ));
        }
        let aside =
            Aside::take(link, stage_parent, "oldlink").map_err(|e| e.message().to_string())?;
        // Without `--force` the pre-flight only lets through a link to
        // the skill's own slot, and as with the skill directory the
        // moved entry is the look that counts.
        let still_ours = fs::read_link(&aside.path).is_ok_and(|target| {
            same_dir(&claude_skills.join(&target), canon)
                || names_slot(&target, claude_skills, canon)
        });
        if !force && !still_ours {
            let refusal = format!(
                "{} changed during the install: it is no longer a link to {}; re-run with \
                 --force to replace it",
                link.display(),
                canon.display()
            );
            return Err(match aside.restore(link) {
                Ok(()) => refusal,
                Err(e) => format!("{refusal}; {e}"),
            });
        }
        *backup = Some(aside);
        fail_at(Step::LinkAside).map_err(|e| e.to_string())?;
    }
    rename(&tmp.path, link)?;
    tmp.keep();
    if !same_dir(link, canon) {
        let _ = fs::remove_file(link);
        return Err(format!(
            "{} -> {} does not resolve to {}",
            link.display(),
            target.display(),
            canon.display()
        ));
    }
    Ok(target)
}

/// A name for a scratch entry of `kind` under `parent`; the caller
/// creates it exclusively and tries again on a collision.
fn scratch_name(parent: &Path, kind: &str) -> PathBuf {
    parent.join(format!(
        ".roostctl-skill-{kind}-{}",
        roost_agent_install::write::nonce()
    ))
}

/// An entry this install created, removed again unless [`Self::keep`]
/// says it went where it belongs. Only a constructor that has just
/// created the entry exclusively makes one, so the guard can never take
/// something another process put at the same name.
struct Scratch {
    path: PathBuf,
    kept: bool,
}

impl Scratch {
    fn dir(parent: &Path, kind: &str) -> Result<Self, CliError> {
        for _ in 0..SCRATCH_TRIES {
            let path = scratch_name(parent, kind);
            match fs::DirBuilder::new().mode(0o755).create(&path) {
                Ok(()) => return Ok(Scratch { path, kept: false }),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(io_failed("cannot create", &path, &e)),
            }
        }
        Err(failed(format!(
            "no free scratch name under {}",
            parent.display()
        )))
    }

    fn link(parent: &Path, target: &Path) -> Result<Self, CliError> {
        for _ in 0..SCRATCH_TRIES {
            let path = scratch_name(parent, "link");
            match std::os::unix::fs::symlink(target, &path) {
                Ok(()) => return Ok(Scratch { path, kept: false }),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(io_failed("cannot create a link at", &path, &e)),
            }
        }
        Err(failed(format!(
            "no free scratch name under {}",
            parent.display()
        )))
    }

    fn keep(mut self) {
        self.kept = true;
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if !self.kept {
            let _ = remove_entry(&self.path);
        }
    }
}

/// The directories `create_dir_all` is about to make, deepest first,
/// removed again (each only while empty) unless [`Self::keep`] says the
/// install held, so a failed one leaves no Claude Code directory behind.
#[derive(Default)]
struct Made {
    dirs: Vec<PathBuf>,
}

impl Made {
    fn missing(path: &Path) -> Self {
        let dirs = path
            .ancestors()
            .take_while(|dir| {
                fs::symlink_metadata(dir).is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
            })
            .map(Path::to_path_buf)
            .collect();
        Made { dirs }
    }

    fn keep(&mut self) {
        self.dirs.clear();
    }
}

impl Drop for Made {
    fn drop(&mut self) {
        for dir in &self.dirs {
            let _ = fs::remove_dir(dir);
        }
    }
}

/// A destination moved aside into a directory this install created
/// exclusively, so the rename can never land on, or later delete,
/// another process's entry.
struct Aside {
    holder: PathBuf,
    path: PathBuf,
}

impl Aside {
    fn take(from: &Path, parent: &Path, kind: &str) -> Result<Self, CliError> {
        let mut holder = Scratch::dir(parent, kind)?;
        let path = holder.path.join("entry");
        rename(from, &path).map_err(failed)?;
        holder.kept = true;
        Ok(Aside {
            holder: holder.path.clone(),
            path,
        })
    }

    fn restore(&self, to: &Path) -> Result<(), String> {
        rename(&self.path, to)
            .map_err(|e| format!("{e}; the previous copy is at {}", self.path.display()))?;
        fs::remove_dir(&self.holder)
            .map_err(|e| format!("cannot remove {}: {e}", self.holder.display()))
    }

    fn discard(&self) -> io::Result<()> {
        fs::remove_dir_all(&self.holder)
    }

    /// Delete a moved directory, and in it only `entries`. A program that
    /// still has it open can add a file after the last look, and the
    /// directory that holds such a file is not empty, so both stay. Nothing
    /// swapped for a link since then is followed out of it either.
    fn discard_checked(&self, entries: &Entries) -> io::Result<()> {
        use rustix::fs::{open, openat, unlinkat, AtFlags, Mode, OFlags};
        let flags = OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let root = open(&self.path, flags, Mode::empty())?;
        for (rel, kind) in entries.iter().rev() {
            let (Some(parent), Some(name)) = (rel.parent(), rel.file_name()) else {
                continue;
            };
            let kind = if kind.is_dir() {
                AtFlags::REMOVEDIR
            } else {
                AtFlags::empty()
            };
            parent
                .iter()
                .try_fold(root.try_clone()?, |dir, part| {
                    openat(&dir, part, flags, Mode::empty())
                })
                .and_then(|dir| unlinkat(&dir, name, kind))
                .or_else(|e| match e {
                    rustix::io::Errno::NOENT => Ok(()),
                    e => Err(e),
                })?;
        }
        fs::remove_dir(&self.path)?;
        fs::remove_dir(&self.holder)
    }
}

fn write_stage(stage: &Path, files: &[(&str, &str)], marker: &str) -> Result<(), CliError> {
    for (rel, text) in files.iter().copied().chain([(MARKER, marker)]) {
        let path = stage.join(rel);
        if let Some(parent) = path.parent() {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o755)
                .create(parent)
                .map_err(|e| io_failed("cannot create", parent, &e))?;
        }
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o644)
            .open(&path)
            .and_then(|mut file| file.write_all(text.as_bytes()))
            .map_err(|e| io_failed("cannot write", &path, &e))?;
    }
    Ok(())
}

/// Who wrote the copy, which files, and their fingerprint. Versions from
/// before the fingerprint read its line as one more file name, which they
/// accept because it is a plain relative path.
fn marker_text(version: &str, files: &[(&str, &str)]) -> String {
    let mut text = format!("{MARKER_HEAD} ({version})\n");
    for (path, _) in files {
        text.push_str(path);
        text.push('\n');
    }
    text + &status::marker_line(files)
}

/// The version that wrote an installed marker, or `None` when this command
/// did not write it.
fn marker_version(text: &str) -> Option<&str> {
    let version = text
        .lines()
        .next()?
        .strip_prefix(MARKER_HEAD)?
        .strip_prefix(" (")?
        .strip_suffix(')')?;
    (!version.is_empty()).then_some(version)
}

/// The files an installed marker lists, or `None` when it is not one
/// this command wrote.
fn marker_files(text: &str) -> Option<Vec<PathBuf>> {
    marker_version(text)?;
    text.lines()
        .skip(1)
        .filter(|line| !line.is_empty() && status::fingerprint_line(line).is_none())
        .map(|line| plain_relative(line).then(|| PathBuf::from(line)))
        .collect()
}

fn plain_relative(path: &str) -> bool {
    path != MARKER
        && Path::new(path)
            .components()
            .all(|c| matches!(c, Component::Normal(_)))
        && !path.is_empty()
}

/// Paths in a directory, each after the directory that holds it.
type Entries = Vec<(PathBuf, fs::FileType)>;

/// Every entry under `root`, relative to it, without following a link.
fn walk(root: &Path, rel: &Path, found: &mut Entries) -> io::Result<()> {
    for entry in fs::read_dir(root.join(rel))? {
        let entry = entry?;
        let path = rel.join(entry.file_name());
        let kind = entry.file_type()?;
        found.push((path.clone(), kind));
        if kind.is_dir() {
            walk(root, &path, found)?;
        }
    }
    Ok(())
}

/// Is `dir` a copy this command wrote, holding only what its marker
/// lists, and is it already the copy `files` would write?
fn inspect(dir: &Path, marker: &str, files: &[(&str, &str)]) -> io::Result<Inspection> {
    let mut entries = Vec::new();
    walk(dir, Path::new(""), &mut entries)?;
    entries
        .retain(|(rel, kind)| !kind.is_file() || rel.file_name() != Some(OsStr::new(FINDER_FILE)));
    if entries.is_empty() {
        return Ok(Inspection::Empty);
    }
    let installed = match read_regular(&dir.join(MARKER), MARKER_CAP, false) {
        Ok(bytes) => match String::from_utf8(bytes) {
            Ok(text) => text,
            Err(_) => {
                return Ok(Inspection::Unmanaged(format!(
                    "has a {MARKER} marker that is not UTF-8"
                )))
            }
        },
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Ok(Inspection::Unmanaged(format!(
                "has no {MARKER} marker, so roostctl did not write it"
            )))
        }
        Err(e) => {
            return Ok(Inspection::Unmanaged(format!(
                "has a {MARKER} marker roostctl cannot read ({e})"
            )))
        }
    };
    let Some(listed) = marker_files(&installed) else {
        return Ok(Inspection::Unmanaged(format!(
            "has a {MARKER} marker roostctl did not write"
        )));
    };
    for (rel, kind) in &entries {
        let expected = if kind.is_dir() {
            listed
                .iter()
                .any(|file| file.starts_with(rel) && file != rel)
        } else {
            kind.is_file() && (rel == Path::new(MARKER) || listed.contains(rel))
        };
        if !expected {
            return Ok(Inspection::Unmanaged(format!(
                "holds {}, which roostctl did not write",
                rel.display()
            )));
        }
    }
    if installed != marker {
        return Ok(Inspection::Managed { unchanged: false });
    }
    for (rel, text) in files {
        let cap = text.len() as u64 + 1;
        match read_regular(&dir.join(rel), cap, false) {
            Ok(bytes) if bytes == text.as_bytes() => {}
            _ => return Ok(Inspection::Managed { unchanged: false }),
        }
    }
    Ok(Inspection::Managed { unchanged: true })
}

/// A regular file's bytes, at most `cap` of them, opened without
/// blocking (a FIFO never hangs this) and, unless `follow`, without
/// following a link at `path`.
fn read_regular(path: &Path, cap: u64, follow: bool) -> io::Result<Vec<u8>> {
    let flags = libc::O_NONBLOCK | if follow { 0 } else { libc::O_NOFOLLOW };
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(flags)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::other("not a regular file"));
    }
    let too_large = || io::Error::other(format!("larger than {cap} bytes"));
    if meta.len() > cap {
        return Err(too_large());
    }
    let mut bytes = Vec::new();
    file.take(cap + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > cap {
        return Err(too_large());
    }
    Ok(bytes)
}

fn check_parents(parents: &[&Path], project: bool) -> Result<(), CliError> {
    for parent in parents {
        let meta = match fs::symlink_metadata(parent) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(io_failed("cannot inspect", parent, &e)),
            Ok(meta) => meta,
        };
        if meta.file_type().is_symlink() {
            if project {
                return Err(failed(format!(
                    "{} is a symlink; --project writes only inside this directory",
                    parent.display()
                )));
            }
            if !fs::metadata(parent).is_ok_and(|m| m.is_dir()) {
                return Err(failed(format!(
                    "{} is a symlink that does not lead to a directory",
                    parent.display()
                )));
            }
        } else if !meta.is_dir() {
            return Err(failed(format!(
                "{} exists and is not a directory",
                parent.display()
            )));
        }
    }
    Ok(())
}

/// Do the two destinations share a directory, or does one hold the
/// other? Judged on the physical directories, with a link already at
/// `link` left unfollowed: a link to the canonical directory is the
/// normal case, not an overlap.
fn overlaps(canon: &Path, link: &Path) -> Result<bool, CliError> {
    if let (Some(a), Some(b)) = (canon.parent(), link.parent()) {
        if let (Ok(a), Ok(b)) = (fs::metadata(a), fs::metadata(b)) {
            if a.dev() == b.dev() && a.ino() == b.ino() {
                return Ok(true);
            }
        }
    }
    let a = slot(canon).map_err(|e| io_failed("cannot resolve", canon, &e))?;
    let b = slot(link).map_err(|e| io_failed("cannot resolve", link, &e))?;
    Ok(a.starts_with(&b) || b.starts_with(&a))
}

/// `path`'s physical location without following `path` itself: its
/// deepest existing ancestor resolved, the rest appended.
fn slot(path: &Path) -> io::Result<PathBuf> {
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::other("no file name"))?;
    let parent = path.parent().ok_or_else(|| io::Error::other("no parent"))?;
    Ok(physical(parent)?.join(name))
}

fn physical(path: &Path) -> io::Result<PathBuf> {
    let mut current = path.to_path_buf();
    let mut suffix = Vec::new();
    loop {
        match fs::canonicalize(&current) {
            Ok(real) => {
                return Ok(suffix.iter().rev().fold(real, |acc, part| acc.join(part)));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let name = current
                    .file_name()
                    .ok_or_else(|| io::Error::other("no existing ancestor"))?
                    .to_os_string();
                suffix.push(name);
                if !current.pop() {
                    return Err(e);
                }
            }
            Err(e) => return Err(e),
        }
    }
}

/// Does the dangling link at `link` name `canon`'s slot?
fn targets_slot(link: &Path, canon: &Path) -> bool {
    match (fs::read_link(link), link.parent()) {
        (Ok(target), Some(dir)) => names_slot(&target, dir, canon),
        _ => false,
    }
}

/// Does `target`, read from a link in `dir`, name `canon`'s slot? Only a
/// target whose `..` all come first is judged, so a missing directory
/// cannot be stepped over by `missing/../`.
fn names_slot(target: &Path, dir: &Path, canon: &Path) -> bool {
    let base = if target.is_absolute() {
        PathBuf::from("/")
    } else {
        match fs::canonicalize(dir) {
            Ok(base) => base,
            Err(_) => return false,
        }
    };
    let mut joined = base;
    let mut seen_name = false;
    for part in target.components() {
        match part {
            Component::RootDir | Component::CurDir => {}
            Component::ParentDir if !seen_name => {
                joined.pop();
            }
            Component::Normal(name) => {
                seen_name = true;
                joined.push(name);
            }
            Component::ParentDir | Component::Prefix(_) => return false,
        }
    }
    matches!((slot(&joined), slot(canon)), (Ok(a), Ok(b)) if a == b)
}

fn same_dir(a: &Path, b: &Path) -> bool {
    match (fs::metadata(a), fs::metadata(b)) {
        (Ok(a), Ok(b)) => a.is_dir() && b.is_dir() && a.dev() == b.dev() && a.ino() == b.ino(),
        _ => false,
    }
}

/// `to` spelled relative to the directory `from`; both absolute and
/// resolved.
fn relative(from: &Path, to: &Path) -> Option<PathBuf> {
    if !from.is_absolute() || !to.is_absolute() {
        return None;
    }
    let from: Vec<Component<'_>> = from.components().collect();
    let to: Vec<Component<'_>> = to.components().collect();
    let common = from.iter().zip(&to).take_while(|(a, b)| a == b).count();
    let mut path = PathBuf::new();
    for _ in common..from.len() {
        path.push("..");
    }
    for part in &to[common..] {
        path.push(part.as_os_str());
    }
    (!path.as_os_str().is_empty()).then_some(path)
}

/// Remove `path` itself: a directory with what it holds, anything else
/// (a link included, never what it points to) as one entry.
fn remove_entry(path: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if meta.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
}

/// Does Claude Code already load a Roost plugin, from the user's
/// settings or from the tab environment? Any doubt is a no.
fn roost_plugin_loaded(claude_dir: &Path, plugin_dirs: Option<&OsStr>) -> bool {
    fn is_roost(id: &str) -> bool {
        id.eq_ignore_ascii_case(SKILL_NAME)
    }
    let read_json = |path: &Path| {
        read_regular(path, PROBE_CAP, true)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
    };
    let settings = read_json(&claude_dir.join("settings.json")).is_some_and(|settings| {
        settings
            .get("enabledPlugins")
            .and_then(|plugins| plugins.as_object())
            .is_some_and(|plugins| {
                plugins.iter().any(|(id, on)| {
                    on.as_bool() == Some(true) && id.split('@').next().is_some_and(is_roost)
                })
            })
    });
    settings
        || plugin_dirs.is_some_and(|dirs| {
            dirs.as_bytes()
                .split(|&b| b == b':')
                .filter(|dir| !dir.is_empty())
                .take(PROBED_PLUGIN_DIRS)
                .any(|dir| {
                    let manifest =
                        Path::new(OsStr::from_bytes(dir)).join(".claude-plugin/plugin.json");
                    read_json(&manifest).is_some_and(|plugin| {
                        plugin
                            .get("name")
                            .and_then(|name| name.as_str())
                            .is_some_and(is_roost)
                    })
                })
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    const V1: &[(&str, &str)] = &[
        ("SKILL.md", "---\nname: roost\n---\n# one\n"),
        ("references/a.md", "a\n"),
    ];
    const V2: &[(&str, &str)] = &[
        ("SKILL.md", "---\nname: roost\n---\n# two\n"),
        ("references/a.md", "a, revised\n"),
    ];
    const V3_DROPS_A: &[(&str, &str)] = &[
        ("SKILL.md", "---\nname: roost\n---\n# three\n"),
        ("references/b.md", "b\n"),
    ];

    struct World {
        _scratch: tempfile::TempDir,
        home: PathBuf,
        cwd: PathBuf,
    }

    impl World {
        fn new() -> Self {
            let scratch = tempfile::tempdir().expect("scratch");
            let root = fs::canonicalize(scratch.path()).expect("resolve");
            let home = root.join("home");
            let cwd = root.join("repo");
            fs::create_dir_all(&home).expect("home");
            fs::create_dir_all(&cwd).expect("repo");
            World {
                _scratch: scratch,
                home,
                cwd,
            }
        }

        /// A home with a pre-existing Claude Code directory.
        fn with_claude() -> Self {
            let world = World::new();
            fs::create_dir(world.home.join(".claude")).expect("claude");
            world
        }

        fn env<'a>(&'a self, files: &'a [(&'a str, &'a str)]) -> Env<'a> {
            Env {
                home: Some(&self.home),
                cwd: Some(&self.cwd),
                claude_config_dir: None,
                plugin_dirs: None,
                version: "9.9.9",
                files,
            }
        }

        fn install(&self, args: &Args, files: &[(&str, &str)]) -> Result<Installed, CliError> {
            install(args, &self.env(files), &|_| Ok(()))
        }

        fn canon(&self) -> PathBuf {
            self.home.join(".agents/skills/roost")
        }

        fn link(&self) -> PathBuf {
            self.home.join(".claude/skills/roost")
        }

        /// Every name under the root that an install leaves behind only
        /// by mistake.
        fn leftovers(&self) -> Vec<PathBuf> {
            self.leftovers_but(&[])
        }

        fn leftovers_but(&self, planted: &[&str]) -> Vec<PathBuf> {
            let mut found = Vec::new();
            let root = self.home.parent().expect("root");
            walk(root, Path::new(""), &mut found).expect("walk");
            found
                .into_iter()
                .map(|(path, _)| path)
                .filter(|path| {
                    path.file_name()
                        .and_then(OsStr::to_str)
                        .is_some_and(|name| {
                            name.starts_with(".roostctl-skill-") && !planted.contains(&name)
                        })
                })
                .collect()
        }
    }

    fn user() -> Args {
        Args::default()
    }

    fn assert_tree(dir: &Path, files: &[(&str, &str)], version: &str) {
        for (rel, text) in files {
            assert_eq!(
                fs::read_to_string(dir.join(rel)).unwrap_or_else(|e| panic!("{rel}: {e}")),
                *text,
                "{rel}"
            );
        }
        assert_eq!(
            fs::read_to_string(dir.join(MARKER)).expect("marker"),
            marker_text(version, files)
        );
        let mut found = Vec::new();
        walk(dir, Path::new(""), &mut found).expect("walk");
        let files_found = found.iter().filter(|(_, kind)| kind.is_file()).count();
        assert_eq!(files_found, files.len() + 1, "{found:?}");
    }

    fn assert_refused(result: Result<Installed, CliError>, needle: &str) {
        let error = result.expect_err("refused");
        assert_eq!(error.exit_code(), 1, "{error:?}");
        assert_eq!(error.code(), "failed", "{error:?}");
        assert!(error.message().contains(needle), "{error:?}");
    }

    #[test]
    fn a_fresh_user_install_writes_the_skill_and_a_relative_link() {
        let world = World::new();
        let installed = world.install(&user(), V1).expect("install");
        assert_eq!(installed.status, "installed");
        assert_eq!(installed.scope, "user");
        assert_eq!(installed.skill, "roost");
        assert_eq!(installed.version, "9.9.9");
        assert_eq!(installed.dir, lossy(&world.canon()));
        assert_eq!(installed.files, vec!["SKILL.md", "references/a.md"]);
        assert_eq!(installed.link, Some(lossy(&world.link())));
        assert_eq!(
            installed.target.as_deref(),
            Some("../../.agents/skills/roost")
        );
        assert_eq!(installed.note, None);
        assert_tree(&world.canon(), V1, "9.9.9");
        assert_eq!(
            fs::read_link(world.link()).expect("a link"),
            PathBuf::from("../../.agents/skills/roost")
        );
        assert!(same_dir(&world.link(), &world.canon()));
        assert_eq!(
            fs::read_to_string(world.canon().join(MARKER)).expect("marker"),
            concat!(
                "managed by roostctl skill install (9.9.9)\nSKILL.md\nreferences/a.md\n",
                "files sha256 (e9e29c9d8e37cd5a35562aea01e75f92a68b49c10a172cb7e38f23f138c1e658)\n"
            )
        );
    }

    #[test]
    fn a_second_install_is_unchanged_and_writes_nothing() {
        let world = World::with_claude();
        world.install(&user(), V1).expect("first");
        let inode = fs::metadata(world.canon()).expect("dir").ino();
        let installed = world.install(&user(), V1).expect("second");
        assert_eq!(installed.status, "unchanged");
        assert_eq!(
            installed.target.as_deref(),
            Some("../../.agents/skills/roost")
        );
        assert_eq!(fs::metadata(world.canon()).expect("dir").ino(), inode);
    }

    #[test]
    fn new_content_is_an_update_and_a_dropped_file_goes_with_it() {
        let world = World::new();
        world.install(&user(), V1).expect("v1");
        let installed = world.install(&user(), V2).expect("v2");
        assert_eq!(installed.status, "updated");
        assert_tree(&world.canon(), V2, "9.9.9");

        // An upgrade that drops a file.
        let installed = world.install(&user(), V3_DROPS_A).expect("v3");
        assert_eq!(installed.status, "updated");
        assert_tree(&world.canon(), V3_DROPS_A, "9.9.9");
        assert!(!world.canon().join("references/a.md").exists());

        let newer = Env {
            version: "10.0.0",
            ..world.env(V3_DROPS_A)
        };
        let installed = install(&user(), &newer, &|_| Ok(())).expect("a version bump");
        assert_eq!(installed.status, "updated");
        assert_tree(&world.canon(), V3_DROPS_A, "10.0.0");
    }

    #[test]
    fn no_claude_neither_creates_nor_touches_the_link() {
        let world = World::new();
        let args = Args {
            no_claude: true,
            ..user()
        };
        let installed = world.install(&args, V1).expect("install");
        assert_eq!(installed.link, None);
        assert_eq!(installed.target, None);
        assert!(fs::symlink_metadata(world.link()).is_err());

        fs::create_dir_all(world.link()).expect("a dir where the link would go");
        let installed = world.install(&args, V2).expect("update");
        assert_eq!(installed.status, "updated");
        assert!(fs::symlink_metadata(world.link())
            .expect("still there")
            .is_dir());
    }

    #[test]
    fn project_installs_into_the_working_directory_with_no_link() {
        let world = World::new();
        let args = Args {
            project: true,
            ..user()
        };
        let installed = world.install(&args, V1).expect("install");
        assert_eq!(installed.scope, "project");
        assert_eq!(
            installed.dir,
            lossy(&world.cwd.join(".agents/skills/roost"))
        );
        assert_eq!(installed.link, None);
        assert_tree(&world.cwd.join(".agents/skills/roost"), V1, "9.9.9");
        assert!(!world.cwd.join(".claude").exists());
        assert!(!world.home.join(".agents").exists());
    }

    #[test]
    fn project_with_claude_links_inside_the_working_directory() {
        let world = World::new();
        let args = Args {
            project: true,
            claude: true,
            ..user()
        };
        let installed = world.install(&args, V1).expect("install");
        let link = world.cwd.join(".claude/skills/roost");
        assert_eq!(installed.link, Some(lossy(&link)));
        assert_eq!(
            fs::read_link(&link).expect("link"),
            PathBuf::from("../../.agents/skills/roost")
        );
        assert!(same_dir(&link, &world.cwd.join(".agents/skills/roost")));
        assert!(!world.home.join(".claude").exists());
    }

    #[test]
    fn claude_with_no_claude_is_usage() {
        let world = World::new();
        let args = Args {
            claude: true,
            no_claude: true,
            ..user()
        };
        let error = world.install(&args, V1).expect_err("usage");
        assert_eq!(error.exit_code(), 2);
        assert_eq!(error.code(), "usage");
        assert!(!world.home.join(".agents").exists());
    }

    #[test]
    fn an_unmanaged_destination_is_refused_and_force_replaces_it() {
        let elsewhere = |world: &World| {
            let dir = world.home.join("elsewhere");
            fs::create_dir_all(&dir).expect("elsewhere");
            fs::write(dir.join("keep.txt"), "the user's").expect("keep");
            dir
        };
        type Plant = fn(&World, &Path, &Path);
        let shapes: [(&str, Plant, &str); 4] = [
            (
                "an unmanaged dir",
                |_, at, _| {
                    fs::create_dir_all(at).expect("dir");
                    fs::write(at.join("SKILL.md"), "hand-written").expect("file");
                },
                "has no .roostctl-managed marker",
            ),
            (
                "a regular file",
                |_, at, _| fs::write(at, "file").expect("file"),
                "not a directory",
            ),
            (
                "a foreign symlink",
                |_, at, target| symlink(target, at).expect("link"),
                "is a symlink",
            ),
            (
                "an extra file in a managed copy",
                |world, at, _| {
                    world.install(&user(), V1).expect("managed");
                    fs::write(at.join("notes.md"), "mine").expect("extra");
                },
                "holds notes.md",
            ),
        ];
        for (shape, plant, needle) in shapes {
            let world = World::new();
            let target = elsewhere(&world);
            fs::create_dir_all(world.canon().parent().expect("parent")).expect("skills");
            plant(&world, &world.canon(), &target);
            let before = fs::symlink_metadata(world.canon()).expect("planted").ino();
            assert_refused(world.install(&user(), V1), needle);
            assert_eq!(
                fs::symlink_metadata(world.canon())
                    .expect("untouched")
                    .ino(),
                before,
                "{shape}"
            );

            let forced = Args {
                force: true,
                ..user()
            };
            let installed = world.install(&forced, V1).expect(shape);
            assert_eq!(installed.status, "updated", "{shape}");
            assert_tree(&world.canon(), V1, "9.9.9");
            assert_eq!(
                fs::read_to_string(target.join("keep.txt")).expect(shape),
                "the user's",
                "{shape}: --force followed a symlink"
            );
            assert!(world.leftovers().is_empty(), "{shape}");
        }

        type PlantLink = fn(&Path, &Path);
        let links: [(&str, PlantLink); 3] = [
            ("a real dir", |at, _| fs::create_dir(at).expect("dir")),
            ("a file", |at, _| fs::write(at, "x").expect("file")),
            ("a foreign symlink", |at, target| {
                symlink(target, at).expect("link")
            }),
        ];
        for (shape, plant) in links {
            let world = World::new();
            let target = elsewhere(&world);
            fs::create_dir_all(world.link().parent().expect("parent")).expect("skills");
            plant(&world.link(), &target);
            assert_refused(world.install(&user(), V1), "re-run with --force");
            assert!(!world.canon().exists(), "{shape}: wrote before refusing");

            let forced = Args {
                force: true,
                ..user()
            };
            world.install(&forced, V1).expect(shape);
            assert!(same_dir(&world.link(), &world.canon()), "{shape}");
            assert_eq!(
                fs::read_to_string(target.join("keep.txt")).expect(shape),
                "the user's",
                "{shape}: --force followed a symlink"
            );
            assert!(world.leftovers().is_empty(), "{shape}");
        }
    }

    #[test]
    fn a_dotfiles_symlinked_claude_dir_is_followed_and_linked_relative_to_it() {
        let world = World::new();
        let dotfiles = world.home.join("dotfiles/claude");
        fs::create_dir_all(&dotfiles).expect("dotfiles");
        symlink(&dotfiles, world.home.join(".claude")).expect("~/.claude link");

        let installed = world.install(&user(), V1).expect("install");
        assert_eq!(installed.status, "installed");
        let real_link = dotfiles.join("skills/roost");
        assert_eq!(
            fs::read_link(&real_link).expect("the link lands in the dotfiles tree"),
            PathBuf::from("../../../.agents/skills/roost")
        );
        assert!(same_dir(&world.link(), &world.canon()));
        assert_eq!(
            world.install(&user(), V1).expect("again").status,
            "unchanged"
        );
    }

    #[test]
    fn aliased_or_nested_destinations_are_refused_even_with_force() {
        let forced = Args {
            force: true,
            ..user()
        };
        // ~/.claude/skills is ~/.agents/skills: the link would replace the skill.
        let world = World::new();
        fs::create_dir_all(world.home.join(".agents/skills")).expect("skills");
        fs::create_dir_all(world.home.join(".claude")).expect("claude");
        symlink(
            world.home.join(".agents/skills"),
            world.home.join(".claude/skills"),
        )
        .expect("alias");
        assert_refused(world.install(&forced, V1), "re-run with --no-claude");
        assert!(!world.canon().exists());

        // ~/.claude/skills is inside the skill itself.
        let world = World::new();
        world
            .install(
                &Args {
                    no_claude: true,
                    ..user()
                },
                V1,
            )
            .expect("managed");
        fs::create_dir_all(world.home.join(".claude")).expect("claude");
        symlink(world.canon(), world.home.join(".claude/skills")).expect("nested");
        assert_refused(world.install(&forced, V1), "re-run with --no-claude");
        assert_tree(&world.canon(), V1, "9.9.9");

        // ~/.claude is ~/.agents.
        let world = World::new();
        fs::create_dir_all(world.home.join(".agents")).expect("agents");
        symlink(world.home.join(".agents"), world.home.join(".claude")).expect("alias");
        assert_refused(world.install(&forced, V1), "re-run with --no-claude");
        assert!(world.leftovers().is_empty());
    }

    #[test]
    fn project_refuses_a_symlinked_parent() {
        for parent in [".agents", ".agents/skills", ".claude", ".claude/skills"] {
            let world = World::new();
            let outside = world.home.join("outside");
            fs::create_dir_all(&outside).expect("outside");
            let at = world.cwd.join(parent);
            fs::create_dir_all(at.parent().expect("parent")).expect("parent");
            symlink(&outside, &at).expect("link");
            let args = Args {
                project: true,
                claude: true,
                force: true,
                ..user()
            };
            assert_refused(world.install(&args, V1), "is a symlink");
            assert_eq!(
                fs::read_dir(&outside).expect("outside").count(),
                0,
                "{parent}: wrote outside the project"
            );
        }
    }

    #[test]
    fn a_dangling_link_to_the_skill_is_recreated_without_force() {
        let world = World::with_claude();
        world.install(&user(), V1).expect("install");
        fs::remove_dir_all(world.canon()).expect("the skill went away");
        assert!(fs::metadata(world.link()).is_err(), "the link dangles");

        let installed = world.install(&user(), V1).expect("recover");
        assert_eq!(installed.status, "updated");
        assert!(same_dir(&world.link(), &world.canon()));

        // A link retargeted after the pre-flight is not replaced.
        let world = World::with_claude();
        world.install(&user(), V1).expect("install");
        fs::remove_dir_all(world.canon()).expect("the skill went away");
        let link = world.link();
        let retarget = |step: Step| {
            if step == Step::SkillPlaced {
                fs::remove_file(&link)?;
                symlink("../../elsewhere", &link)?;
            }
            Ok(())
        };
        assert_refused(
            install(&user(), &world.env(V1), &retarget),
            "is no longer a link to",
        );
        assert_eq!(
            fs::read_link(world.link()).expect("kept"),
            Path::new("../../elsewhere")
        );
        assert!(fs::symlink_metadata(world.canon()).is_err(), "rolled back");
        assert!(world.leftovers().is_empty(), "{:?}", world.leftovers());

        // A dangling link to anywhere else is still foreign.
        let world = World::new();
        fs::create_dir_all(world.link().parent().expect("parent")).expect("skills");
        symlink("../../.agents/skills/missing/../roost", world.link()).expect("dodgy");
        assert_refused(world.install(&user(), V1), "is a symlink");
        let world = World::new();
        fs::create_dir_all(world.link().parent().expect("parent")).expect("skills");
        symlink("../../gone", world.link()).expect("dangling");
        assert_refused(world.install(&user(), V1), "is a symlink");
    }

    #[test]
    fn a_failure_after_the_swap_rolls_both_destinations_back() {
        let world = World::with_claude();
        world.install(&user(), V1).expect("v1");
        let link_before = fs::read_link(world.link()).expect("link");

        let error = install(&user(), &world.env(V2), &|step| match step {
            Step::SkillPlaced => Err(io::Error::other("injected")),
            Step::SkillStaged | Step::LinkAside => Ok(()),
        })
        .expect_err("the hook fails the install");
        assert!(error.message().contains("injected"), "{error:?}");
        assert_tree(&world.canon(), V1, "9.9.9");
        assert_eq!(fs::read_link(world.link()).expect("link"), link_before);
        assert!(world.leftovers().is_empty(), "{:?}", world.leftovers());

        // Failing once the forced link slot's directory is moved aside puts
        // that directory back as well as the previous skill.
        let world = World::new();
        world
            .install(
                &Args {
                    no_claude: true,
                    ..user()
                },
                V1,
            )
            .expect("v1 without a link");
        fs::create_dir_all(world.link()).expect("a real dir");
        fs::write(world.link().join("mine.md"), "mine").expect("file");
        let forced = Args {
            force: true,
            ..user()
        };
        let error = install(&forced, &world.env(V2), &|step| match step {
            Step::SkillStaged | Step::SkillPlaced => Ok(()),
            Step::LinkAside => Err(io::Error::other("injected at the link")),
        })
        .expect_err("fails");
        assert!(
            error.message().contains("injected at the link"),
            "{error:?}"
        );
        assert_tree(&world.canon(), V1, "9.9.9");
        assert_eq!(
            fs::read_to_string(world.link().join("mine.md")).expect("restored"),
            "mine"
        );
        assert!(world.leftovers().is_empty(), "{:?}", world.leftovers());
    }

    #[test]
    fn no_scratch_entry_survives_any_path() {
        let world = World::new();
        world.install(&user(), V1).expect("install");
        world.install(&user(), V2).expect("update");
        world.install(&user(), V2).expect("unchanged");
        let forced = Args {
            force: true,
            ..user()
        };
        fs::write(world.canon().join("extra.md"), "x").expect("extra");
        world.install(&forced, V1).expect("forced");
        let _ = install(&user(), &world.env(V2), &|_| Err(io::Error::other("x")));
        assert!(world.leftovers().is_empty(), "{:?}", world.leftovers());
    }

    #[test]
    fn the_note_names_a_roost_plugin_claude_already_loads() {
        let world = World::new();
        fs::create_dir_all(world.home.join(".claude")).expect("claude");
        fs::write(
            world.home.join(".claude/settings.json"),
            r#"{"enabledPlugins": {"Roost@roost": true, "other@x": true}}"#,
        )
        .expect("settings");
        let installed = world.install(&user(), V1).expect("install");
        assert_eq!(installed.note, Some(plugin_note(&world.link())));

        let quiet = world
            .install(
                &Args {
                    no_claude: true,
                    ..user()
                },
                V1,
            )
            .expect("no link, no note");
        assert_eq!(quiet.note, None);

        fs::write(
            world.home.join(".claude/settings.json"),
            r#"{"enabledPlugins": {"roost@roost": false}}"#,
        )
        .expect("settings");
        assert_eq!(world.install(&user(), V1).expect("off").note, None);

        let plugin = world.home.join("cache/roost");
        fs::create_dir_all(plugin.join(".claude-plugin")).expect("plugin");
        fs::write(
            plugin.join(".claude-plugin/plugin.json"),
            r#"{"name":"roost"}"#,
        )
        .expect("manifest");
        let dirs = format!("/nowhere:{}", plugin.display());
        let env = Env {
            plugin_dirs: Some(OsStr::new(&dirs)),
            ..world.env(V1)
        };
        let installed = install(&user(), &env, &|_| Ok(())).expect("in a tab");
        assert_eq!(installed.note, Some(plugin_note(&world.link())));
    }

    #[test]
    fn the_probes_never_block_and_never_fail_the_install() {
        let world = World::new();
        fs::create_dir_all(world.home.join(".claude")).expect("claude");
        let fifo = world.home.join(".claude/settings.json");
        let path = std::ffi::CString::new(fifo.as_os_str().as_bytes()).expect("path");
        // SAFETY: a valid NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
        let installed = world
            .install(&user(), V1)
            .expect("a FIFO is no settings file");
        assert_eq!(installed.note, None);

        fs::remove_file(&fifo).expect("fifo");
        let mut big = br#"{"enabledPlugins": {"roost@roost": true}, "pad": ""#.to_vec();
        big.resize(PROBE_CAP as usize + 10, b' ');
        big.extend_from_slice(b"\"}");
        fs::write(&fifo, &big).expect("oversized");
        assert_eq!(world.install(&user(), V1).expect("oversized").note, None);

        fs::write(&fifo, "{not json").expect("malformed");
        assert_eq!(world.install(&user(), V1).expect("malformed").note, None);
    }

    #[test]
    fn home_must_be_absolute() {
        let world = World::new();
        for home in [None, Some(Path::new("relative/home"))] {
            let env = Env {
                home,
                ..world.env(V1)
            };
            let error = install(&user(), &env, &|_| Ok(())).expect_err("no home");
            assert_eq!(error.code(), "failed");
        }
    }

    #[test]
    fn relative_spells_the_way_between_two_directories() {
        assert_eq!(
            relative(
                Path::new("/h/.claude/skills"),
                Path::new("/h/.agents/skills/roost")
            ),
            Some(PathBuf::from("../../.agents/skills/roost"))
        );
        assert_eq!(
            relative(Path::new("/a"), Path::new("/a/b")),
            Some(PathBuf::from("b"))
        );
        assert_eq!(relative(Path::new("a"), Path::new("/b")), None);
    }

    #[test]
    fn a_marker_lists_only_plain_relative_paths() {
        assert_eq!(
            marker_files(&marker_text("1", V1)),
            Some(vec![
                PathBuf::from("SKILL.md"),
                PathBuf::from("references/a.md")
            ])
        );
        for bad in [
            "managed by someone else\n",
            "managed by roostctl skill install (1)\n../escape\n",
            "managed by roostctl skill install (1)\n/abs\n",
            "managed by roostctl skill install (1)\n.roostctl-managed\n",
        ] {
            assert_eq!(marker_files(bad), None, "{bad}");
        }
    }

    #[test]
    fn claude_config_dir_moves_the_link_and_the_settings_probe() {
        let world = World::new();
        let claude = world.home.join("elsewhere/claude");
        fs::create_dir_all(&claude).expect("claude dir");
        fs::write(
            claude.join("settings.json"),
            r#"{"enabledPlugins": {"roost@roost": true}}"#,
        )
        .expect("settings");
        let dir = claude.to_str().expect("UTF-8").to_string();
        let env = Env {
            claude_config_dir: Some(&dir),
            ..world.env(V1)
        };
        let installed = install(&user(), &env, &|_| Ok(())).expect("install");
        let link = claude.join("skills/roost");
        assert_eq!(installed.link, Some(lossy(&link)));
        assert_eq!(
            installed.target.as_deref(),
            Some("../../../.agents/skills/roost")
        );
        assert!(same_dir(&link, &world.canon()));
        assert!(fs::symlink_metadata(world.link()).is_err());
        let note = installed
            .note
            .expect("the settings there enable the plugin");
        assert!(note.contains(&format!("rm {}", link.display())), "{note}");

        // Relative to HOME, as Claude reads it; and an alias of the skill
        // directory is still refused.
        let relative = Env {
            claude_config_dir: Some(".agents"),
            ..world.env(V1)
        };
        let forced = Args {
            force: true,
            ..user()
        };
        assert_refused(
            install(&forced, &relative, &|_| Ok(())),
            "re-run with --no-claude",
        );
    }

    #[test]
    fn a_file_that_appears_after_the_preflight_is_never_deleted() {
        let world = World::new();
        world.install(&user(), V1).expect("v1");
        let canon = world.canon();
        let meddle = |step: Step| {
            if step == Step::SkillStaged {
                fs::write(canon.join("notes.md"), "written meanwhile")?;
            }
            Ok(())
        };
        assert_refused(
            install(&user(), &world.env(V2), &meddle),
            "changed during the install",
        );
        assert_eq!(
            fs::read_to_string(world.canon().join("notes.md")).expect("kept in place"),
            "written meanwhile"
        );
        assert_eq!(
            fs::read_to_string(world.canon().join("SKILL.md")).expect("v1"),
            V1[0].1
        );
        assert!(world.leftovers().is_empty(), "{:?}", world.leftovers());

        let forced = Args {
            force: true,
            ..user()
        };
        install(&forced, &world.env(V2), &meddle).expect("--force replaces it");
        assert_tree(&world.canon(), V2, "9.9.9");
        assert!(world.leftovers().is_empty(), "{:?}", world.leftovers());
    }

    #[test]
    fn a_directory_that_replaces_the_link_after_the_preflight_is_never_deleted() {
        let world = World::with_claude();
        world.install(&user(), V1).expect("v1");
        fs::remove_dir_all(world.canon()).expect("the link now dangles");
        let link = world.link();
        let meddle = |step: Step| {
            if step == Step::SkillPlaced {
                fs::remove_file(&link)?;
                fs::create_dir(&link)?;
                fs::write(link.join("notes.md"), "written meanwhile")?;
            }
            Ok(())
        };
        assert_refused(
            install(&user(), &world.env(V1), &meddle),
            "changed during the install",
        );
        assert_eq!(
            fs::read_to_string(world.link().join("notes.md")).expect("kept in place"),
            "written meanwhile"
        );
        assert!(
            fs::symlink_metadata(world.canon()).is_err(),
            "the skill directory is rolled back"
        );
        assert!(world.leftovers().is_empty(), "{:?}", world.leftovers());

        let forced = Args {
            force: true,
            ..user()
        };
        install(&forced, &world.env(V1), &|_| Ok(())).expect("--force replaces it");
        assert!(same_dir(&world.link(), &world.canon()));
        assert!(world.leftovers().is_empty(), "{:?}", world.leftovers());
    }

    #[test]
    fn a_symlink_that_replaces_the_skill_directory_after_the_preflight_is_kept() {
        let world = World::new();
        world.install(&user(), V1).expect("v1");
        let canon = world.canon();
        let elsewhere = canon.with_file_name("moved");
        let swap = |step: Step| {
            if step == Step::SkillStaged {
                fs::rename(&canon, &elsewhere)?;
                symlink(&elsewhere, &canon)?;
            }
            Ok(())
        };
        assert_refused(
            install(&user(), &world.env(V2), &swap),
            "is no longer a directory",
        );
        assert_eq!(fs::read_link(world.canon()).expect("kept"), elsewhere);
        assert_tree(&elsewhere, V1, "9.9.9");
    }

    #[test]
    fn scratch_names_another_process_holds_are_never_removed() {
        let world = World::new();
        let parent = world.home.join(".agents");
        let planted = [".roostctl-skill-stage-0", ".roostctl-skill-old-0"];
        for name in planted {
            fs::create_dir_all(parent.join(name)).expect("planted");
            fs::write(parent.join(name).join("theirs"), "x").expect("planted file");
        }
        world.install(&user(), V1).expect("install");
        world.install(&user(), V2).expect("update");
        let _ = install(&user(), &world.env(V1), &|_| Err(io::Error::other("x")));
        for name in planted {
            assert!(parent.join(name).join("theirs").is_file(), "{name}");
        }
        assert!(
            world.leftovers_but(&planted).is_empty(),
            "{:?}",
            world.leftovers_but(&planted)
        );

        let made = Scratch::dir(&parent, "stage").expect("a scratch dir");
        let path = made.path.clone();
        assert!(path.is_dir());
        drop(made);
        assert!(!path.exists());
    }

    #[test]
    fn the_plugin_note_prints_no_command_for_a_path_it_cannot_spell() {
        let spelled = plugin_note(Path::new("/h/.claude/skills/roost"));
        assert!(
            spelled.contains("`rm /h/.claude/skills/roost`"),
            "{spelled}"
        );
        let lossy = plugin_note(Path::new(OsStr::from_bytes(b"/h\xff/.claude/skills/roost")));
        assert!(!lossy.contains("rm "), "{lossy}");
        assert!(lossy.contains("--no-claude"), "{lossy}");
    }

    // APFS refuses a name that is not UTF-8, so the path cannot exist there.
    #[cfg(not(target_os = "macos"))]
    #[test]
    fn a_path_that_is_not_utf8_still_serializes() {
        let world = World::new();
        let home = world.home.join(std::ffi::OsStr::from_bytes(b"h\xffome"));
        fs::create_dir_all(&home).expect("home");
        let env = Env {
            home: Some(&home),
            ..world.env(V1)
        };
        let installed = install(&user(), &env, &|_| Ok(())).expect("install");
        assert!(installed.dir.contains('\u{fffd}'), "{}", installed.dir);
        let json = serde_json::to_string(&installed).expect("serializes");
        assert!(json.contains("\"status\":\"installed\""), "{json}");
        assert!(home.join(".agents/skills/roost/SKILL.md").is_file());
    }

    #[test]
    fn a_marker_that_cannot_be_read_is_refused_with_its_cause() {
        for (shape, plant, cause) in [
            (
                "oversized",
                (|marker: &Path| {
                    fs::write(marker, vec![b'x'; MARKER_CAP as usize + 1]).expect("big")
                }) as fn(&Path),
                "larger than",
            ),
            (
                "not UTF-8",
                |marker| fs::write(marker, b"\xff\xfe").expect("bytes"),
                "not UTF-8",
            ),
            (
                "a directory",
                |marker| {
                    fs::remove_file(marker).expect("rm");
                    fs::create_dir(marker).expect("dir")
                },
                "not a regular file",
            ),
        ] {
            let world = World::new();
            world.install(&user(), V1).expect("v1");
            plant(&world.canon().join(MARKER));
            let error = world.install(&user(), V2).expect_err(shape);
            assert!(error.message().contains(cause), "{shape}: {error:?}");
            assert!(error.message().contains("--force"), "{shape}: {error:?}");
        }
    }

    #[test]
    fn a_missing_claude_config_override_is_created_instead_of_the_default_dir() {
        let world = World::new();
        let env = Env {
            claude_config_dir: Some("dotfiles/claude"),
            ..world.env(V1)
        };
        let installed = install(&user(), &env, &|_| Ok(())).expect("install");
        let link = world.home.join("dotfiles/claude/skills/roost");
        assert_eq!(installed.link, Some(lossy(&link)));
        assert_eq!(
            installed.target.as_deref(),
            Some("../../../.agents/skills/roost")
        );
        assert!(same_dir(&link, &world.canon()));
        assert!(!world.home.join(".claude").exists());
    }

    #[test]
    fn claude_makes_the_link_and_its_directory_in_a_home_without_claude_code() {
        let world = World::new();
        let args = Args {
            claude: true,
            ..user()
        };
        let installed = world.install(&args, V1).expect("install");
        assert_eq!(installed.status, "installed");
        assert_eq!(installed.link, Some(lossy(&world.link())));
        assert_eq!(installed.note, None);
        assert!(same_dir(&world.link(), &world.canon()));
    }

    #[test]
    fn a_failed_install_takes_back_the_claude_dirs_it_made() {
        let world = World::new();
        let error = install(&user(), &world.env(V1), &|step| match step {
            Step::SkillPlaced => Err(io::Error::other("injected")),
            Step::SkillStaged | Step::LinkAside => Ok(()),
        })
        .expect_err("fails");
        assert!(error.message().contains("injected"), "{error:?}");
        assert!(fs::symlink_metadata(world.home.join(".claude")).is_err());

        // Only what it made: an existing `~/.claude` stays, its new
        // `skills/` goes.
        let world = World::with_claude();
        let _ = install(&user(), &world.env(V1), &|_| Err(io::Error::other("x")));
        assert!(world.home.join(".claude").is_dir());
        assert!(fs::symlink_metadata(world.home.join(".claude/skills")).is_err());
    }

    #[test]
    fn finder_files_neither_block_an_upgrade_nor_change_unchanged() {
        let world = World::with_claude();
        world.install(&user(), V1).expect("v1");
        for at in [".DS_Store", "references/.DS_Store"] {
            fs::write(world.canon().join(at), "finder").expect("finder file");
        }
        assert_eq!(
            world.install(&user(), V1).expect("again").status,
            "unchanged"
        );
        assert!(world.canon().join(".DS_Store").is_file());

        let installed = world
            .install(&user(), V2)
            .expect("an upgrade without --force");
        assert_eq!(installed.status, "updated");
        assert_tree(&world.canon(), V2, "9.9.9");
        assert!(world.leftovers().is_empty(), "{:?}", world.leftovers());

        // The exact name only, and never a directory of that name.
        for (plant, needle) in [
            (
                (|at: &Path| fs::write(at.join("._SKILL.md"), "x").expect("file")) as fn(&Path),
                "holds ._SKILL.md",
            ),
            (
                |at| fs::write(at.join(".DS_Store.bak"), "x").expect("file"),
                "holds .DS_Store.bak",
            ),
            (
                |at| fs::create_dir(at.join(".DS_Store")).expect("dir"),
                "holds .DS_Store",
            ),
        ] {
            let world = World::with_claude();
            world.install(&user(), V1).expect("v1");
            plant(&world.canon());
            assert_refused(world.install(&user(), V2), needle);
        }
    }

    #[test]
    fn a_claude_config_dir_that_is_not_utf8_is_refused_unless_unused() {
        let bad = || Some(std::ffi::OsString::from(OsStr::from_bytes(b"/c\xff")));
        let error = claude_config_dir(&user(), "CLAUDE_CONFIG_DIR", bad()).expect_err("refused");
        assert_eq!(error.code(), "failed");
        assert_eq!(error.exit_code(), 1);
        assert!(error.message().contains("CLAUDE_CONFIG_DIR"), "{error:?}");
        assert!(error.message().contains("--no-claude"), "{error:?}");
        for unused in [
            Args {
                no_claude: true,
                ..user()
            },
            Args {
                project: true,
                ..user()
            },
        ] {
            assert_eq!(
                claude_config_dir(&unused, "CLAUDE_CONFIG_DIR", bad()).expect("not read"),
                None
            );
        }
        assert_eq!(
            claude_config_dir(&user(), "CLAUDE_CONFIG_DIR", Some("/c".into())).expect("read"),
            Some("/c".to_string())
        );
        assert_eq!(
            claude_config_dir(&user(), "CLAUDE_CONFIG_DIR", None).expect("unset"),
            None
        );
    }
}
