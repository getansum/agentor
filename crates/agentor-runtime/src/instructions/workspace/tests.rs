use std::fs;

use super::*;

fn fixture(root: &Path, files: &[(&str, &str)]) {
    for (path, text) in files {
        let path = root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
}

#[test]
fn claude_imports_ignore_code_escape_and_cycles() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("project");
    fixture(temp.path(), &[("outside.md", "outside")]);
    fixture(
        &root,
        &[
            (
                "CLAUDE.md",
                "`@ignored.md`\n\n```md\n@ignored.md\n```\n\n    @ignored.md\n\n@docs/rules.md @docs/../docs/rules.md @../outside.md @~/outside.md @.agentor/local/state.md",
            ),
            ("docs/rules.md", "Imported @../CLAUDE.md"),
            ("ignored.md", "code example"),
        ],
    );
    let mut loader = Loader::default();
    loader.project(&root, &[Path::new("")]).unwrap();
    let names: Vec<_> = loader
        .finish()
        .into_iter()
        .map(|entry| entry.name)
        .collect();
    assert_eq!(
        names,
        [
            PathBuf::from("CLAUDE.md"),
            Path::new("docs").join("rules.md")
        ]
    );
}

#[test]
fn claude_imports_bound_depth_and_total_bytes() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fixture(
        root,
        &[
            ("CLAUDE.md", "@one"),
            ("one", "@two"),
            ("two", "@three"),
            ("three", "@four"),
            ("four", "@five"),
            ("five", "@six"),
            ("six", "too deep"),
        ],
    );
    let mut loader = Loader::default();
    loader.project(root, &[Path::new("")]).unwrap();
    assert_eq!(loader.entries.len(), 1 + MAX_IMPORT_DEPTH);
    assert_eq!(loader.entries.last().unwrap().name, Path::new("five"));
    fs::write(root.join("two"), "x".repeat(MAX_BYTES as usize)).unwrap();
    assert!(matches!(
        Loader::default().project(root, &[Path::new("")]),
        Err(ConfigError::PromptFile {
            source: PromptFileError::TooLarge { .. },
            ..
        })
    ));
}

#[cfg(unix)]
#[test]
fn claude_never_follows_symlinks() {
    use std::os::unix::fs::symlink;

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("project");
    let external = temp.path().join("external");
    fixture(&external, &[("CLAUDE.md", "external fixture")]);
    fixture(&root, &[("CLAUDE.md", "@linked.md @linked-dir/CLAUDE.md")]);
    symlink(external.join("CLAUDE.md"), root.join("linked.md")).unwrap();
    symlink(&external, root.join("linked-dir")).unwrap();
    symlink(&external, root.join(".claude")).unwrap();
    let mut loader = Loader::default();
    loader.project(&root, &[Path::new("")]).unwrap();
    assert_eq!(loader.entries.len(), 1);
}
