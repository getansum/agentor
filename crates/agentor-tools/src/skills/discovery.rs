use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
};

use super::{Skill, metadata::Metadata, paths};

const SOURCES: &[(&str, &str)] = &[
    ("agentor", ".agentor/skills"),
    ("agents", ".agents/skills"),
    ("claude", ".claude/skills"),
    ("claude-command", ".claude/commands"),
];

pub(super) fn discover(
    project: &Path,
    directory: &Path,
    home: Option<&Path>,
    scopes: &[PathBuf],
) -> Vec<Skill> {
    let mut skills = Vec::new();
    let mut visited = BTreeSet::new();
    if let Some(project) = canonical_directory(project) {
        // Walk the launch chain before explicit scopes, so equally deep duplicate names
        // in extra scopes never steal its short IDs.
        if let Some(launch) = canonical_directory(directory).filter(|p| p.starts_with(&project)) {
            project_chain(&project, &launch, &mut skills, &mut visited);
        } else {
            project_chain(&project, &project, &mut skills, &mut visited);
        }
        let scopes: BTreeSet<_> = scopes
            .iter()
            .filter_map(|p| canonical_directory(p))
            .collect();
        for scope in scopes {
            if scope.starts_with(&project) {
                project_chain(&project, &scope, &mut skills, &mut visited);
            } else {
                let label = format!("scope:{}", encode_path(&scope));
                scan(
                    &scope,
                    Path::new(""),
                    &label,
                    SOURCES,
                    &mut skills,
                    &mut visited,
                );
            }
        }
    }
    if let Some(home) = home.and_then(canonical_directory) {
        scan(
            &home,
            Path::new(""),
            "home",
            &[("agentor-config", ".config/agentor/skills")],
            &mut skills,
            &mut visited,
        );
        scan(
            &home,
            Path::new(""),
            "home",
            SOURCES,
            &mut skills,
            &mut visited,
        );
    }
    skills
}

fn canonical_directory(path: &Path) -> Option<PathBuf> {
    let path = path.canonicalize().ok()?;
    (path.is_dir() && !crate::is_private_state(&path)).then_some(path)
}

fn project_chain(
    project: &Path,
    leaf: &Path,
    skills: &mut Vec<Skill>,
    visited: &mut BTreeSet<PathBuf>,
) {
    for scope in leaf.ancestors().take_while(|p| p.starts_with(project)) {
        let Ok(prefix) = scope.strip_prefix(project) else {
            break;
        };
        let label = if prefix.as_os_str().is_empty() {
            "project:.".to_owned()
        } else {
            format!("project:{}", encode_path(prefix))
        };
        scan(project, prefix, &label, SOURCES, skills, visited);
    }
}

fn encode_path(path: &Path) -> String {
    use std::fmt::Write;

    let mut out = String::new();
    for byte in path.as_os_str().as_encoded_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.') {
            out.push(char::from(*byte));
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

fn scan(
    anchor: &Path,
    prefix: &Path,
    label: &str,
    sources: &[(&'static str, &str)],
    skills: &mut Vec<Skill>,
    visited: &mut BTreeSet<PathBuf>,
) {
    for &(source, base) in sources {
        let base = prefix.join(base);
        let Ok(dir) = paths::directory(anchor, &base) else {
            continue;
        };
        if !visited.insert(dir) {
            continue;
        }
        let commands = source == "claude-command";
        let mut files = Vec::new();
        entries(anchor, &base, "", commands, 0, &mut files);
        files.sort_unstable();
        for (name, path) in files {
            let Ok(file) = paths::open(anchor, &path) else {
                continue;
            };
            let Ok(mut metadata) = Metadata::read(file) else {
                continue;
            };
            let Ok(globs) = metadata
                .paths
                .take()
                .map(super::metadata::Paths::compile)
                .transpose()
            else {
                continue;
            };
            skills.push(Skill {
                qualified: format!("@{label}:{source}:{name}"),
                id: String::new(),
                name,
                source,
                scope: anchor.join(prefix),
                anchor: anchor.to_owned(),
                path,
                metadata,
                globs,
            });
        }
    }
}

fn entries(
    anchor: &Path,
    relative: &Path,
    namespace: &str,
    commands: bool,
    depth: usize,
    files: &mut Vec<(String, PathBuf)>,
) {
    const MAX_COMMAND_DEPTH: usize = 16;
    let Ok(dir) = paths::directory(anchor, relative) else {
        return;
    };
    let Ok(iter) = fs::read_dir(dir) else { return };
    for entry in iter.flatten() {
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if commands {
            if kind.is_dir() && depth < MAX_COMMAND_DEPTH && valid_id(name) {
                entries(
                    anchor,
                    &relative.join(name),
                    &format!("{namespace}{name}:"),
                    true,
                    depth + 1,
                    files,
                );
            }
            if let Some(stem) = name.strip_suffix(".md")
                && kind.is_file()
                && valid_id(stem)
            {
                files.push((format!("{namespace}{stem}"), relative.join(name)));
            }
        } else if kind.is_dir() && valid_id(name) {
            files.push((name.to_owned(), relative.join(name).join("SKILL.md")));
        }
    }
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 80
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}
