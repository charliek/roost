//! The agent skill, `skills/roost/` in the repo, built into the binary.
//!
//! One table serves every reader: `roostctl skill show` prints from it,
//! `roostctl skill install` writes it to `~/.agents/skills/roost/`, and the
//! Claude plugin Roost hands its tabs carries it ([`crate::env_delivery`]).
//! `npx skills add` and the plugin marketplace serve the same directory
//! from the repository, so none of them can disagree with the binary.

/// The skill's name: its directory under `skills/`, and its frontmatter
/// `name`.
pub const SKILL_NAME: &str = "roost";

/// The entry file every harness loads.
pub const SKILL_ENTRY: &str = "SKILL.md";

/// Where `skill show <name>` finds a reference by its stem.
pub const REFERENCE_DIR: &str = "references";

/// Every file under `skills/roost/`, by its path relative to that
/// directory with `/` separators, and its contents. A file added there
/// and not listed here fails `the_table_is_the_skill_directory`.
pub const SKILL_FILES: &[(&str, &str)] = &[
    (SKILL_ENTRY, include_str!("../../../skills/roost/SKILL.md")),
    (
        "references/orchestrating-agents.md",
        include_str!("../../../skills/roost/references/orchestrating-agents.md"),
    ),
];

/// `SKILL.md`'s text.
pub fn skill_md() -> &'static str {
    SKILL_FILES
        .iter()
        .find(|(path, _)| *path == SKILL_ENTRY)
        .map(|(_, text)| *text)
        .unwrap_or_default()
}

/// The Markdown files under `references/`, each as its stem (the name
/// `skill show` takes), its path, and its text.
pub fn references() -> impl Iterator<Item = (&'static str, &'static str, &'static str)> {
    SKILL_FILES.iter().filter_map(|(path, text)| {
        let name = path
            .strip_prefix(REFERENCE_DIR)?
            .strip_prefix('/')?
            .strip_suffix(".md")?;
        (!name.is_empty() && !name.contains('/')).then_some((name, *path, *text))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};

    fn skill_dir() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../skills/roost")
    }

    fn files_under(root: &Path, rel: &Path, found: &mut Vec<String>) {
        let dir = root.join(rel);
        for entry in std::fs::read_dir(&dir).unwrap_or_else(|e| panic!("{}: {e}", dir.display())) {
            let entry = entry.expect("entry");
            // Editor and Finder droppings (`.DS_Store`) are not skill files.
            if entry.file_name().as_encoded_bytes().starts_with(b".") {
                continue;
            }
            let path = rel.join(entry.file_name());
            let kind = entry.file_type().expect("file type");
            if kind.is_dir() {
                files_under(root, &path, found);
            } else {
                assert!(kind.is_file(), "{} is not a file", path.display());
                let text = path.to_str().expect("a UTF-8 path").replace('\\', "/");
                found.push(text);
            }
        }
    }

    #[test]
    fn the_walk_skips_dot_files() {
        let scratch = tempfile::tempdir().expect("scratch");
        std::fs::create_dir_all(scratch.path().join("references")).expect("dir");
        std::fs::create_dir_all(scratch.path().join(".git")).expect("dir");
        for file in [
            "SKILL.md",
            ".DS_Store",
            "references/a.md",
            "references/.a.md.swp",
        ] {
            std::fs::write(scratch.path().join(file), "x").expect("file");
        }
        let mut found = Vec::new();
        files_under(scratch.path(), Path::new(""), &mut found);
        found.sort();
        assert_eq!(found, ["SKILL.md", "references/a.md"]);
    }

    #[test]
    fn the_table_is_the_skill_directory() {
        let root = skill_dir();
        let mut on_disk = Vec::new();
        files_under(&root, Path::new(""), &mut on_disk);
        on_disk.sort();
        let mut tabled: Vec<String> = SKILL_FILES.iter().map(|(p, _)| p.to_string()).collect();
        tabled.sort();
        assert_eq!(
            tabled, on_disk,
            "SKILL_FILES must list every file under skills/roost/"
        );
        for (path, text) in SKILL_FILES {
            let disk = std::fs::read_to_string(root.join(path)).expect("a skill file");
            assert!(disk == *text, "{path} differs from the embedded copy");
        }
    }

    #[test]
    fn the_frontmatter_names_roost_with_a_short_description() {
        let text = skill_md();
        assert!(!text.is_empty(), "SKILL.md is embedded");
        let rest = text
            .strip_prefix("---\n")
            .expect("SKILL.md opens with frontmatter");
        let (front, _) = rest.split_once("\n---\n").expect("the frontmatter closes");
        let field = |key: &str| {
            front
                .lines()
                .find_map(|line| line.strip_prefix(key)?.strip_prefix(": "))
        };
        assert_eq!(field("name"), Some(SKILL_NAME));
        let description = field("description").expect("a description");
        // Quoted: it holds `: `, which bare YAML would read as a mapping.
        let text = description
            .strip_prefix('"')
            .and_then(|d| d.strip_suffix('"'))
            .unwrap_or_else(|| panic!("the description is not double-quoted: {description}"));
        assert!(text.contains("Roost"), "{text}");
        assert!(
            text.chars().count() <= 1024,
            "the description is {} characters; the limit is 1024",
            text.chars().count()
        );
    }

    #[test]
    fn every_path_is_relative_and_plain() {
        for (path, _) in SKILL_FILES {
            assert!(!path.starts_with('/'), "{path}");
            assert!(
                path.split('/')
                    .all(|part| !part.is_empty() && part != "." && part != ".."),
                "{path}"
            );
            assert!(!path.starts_with('.'), "{path}: a dotfile would hide");
        }
    }

    #[test]
    fn references_are_the_markdown_files_under_references() {
        for (name, path, _) in references() {
            assert_eq!(path, format!("{REFERENCE_DIR}/{name}.md"));
        }
        assert_eq!(
            references().count(),
            SKILL_FILES
                .iter()
                .filter(|(p, _)| p.starts_with("references/") && p.ends_with(".md"))
                .count()
        );
    }
}
