use std::{fs, path::Path};

use super::*;

fn write(root: &Path, path: &str, text: impl AsRef<[u8]>) {
    let path = root.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

#[test]
fn discovers_sources_and_resolves_collisions_without_losing_provenance() {
    let project = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let p = project.path();
    let h = home.path();
    write(h, ".config/agentor/skills/global/SKILL.md", "global");
    write(h, ".claude/skills/shared/SKILL.md", "home");
    write(h, ".claude/commands/global-cmd.md", "a command");
    write(p, ".agentor/skills/shared/SKILL.md", "project");
    write(p, "src/.agents/skills/shared/SKILL.md", "nested");
    write(p, "src/app/entry", "");
    write(p, "unrelated/.claude/skills/missing/SKILL.md", "never");
    write(p, ".claude/commands/team/review.md", "Review $ARGUMENTS");
    let catalog = Catalog::discover(p, &p.join("src/app"), Some(h));
    let list = catalog.list(json!({})).unwrap();
    assert_eq!(list["total"], 6);
    let read = |id| catalog.read(json!({"id":id})).unwrap();
    assert_eq!(read("shared")["text"], "nested");
    assert_eq!(read("global")["provenance"]["source"], "agentor-config");
    assert_eq!(read("@home:claude:shared")["text"], "home");
    assert_eq!(read("@project:.:agentor:shared")["text"], "project");
    assert!(catalog.read(json!({"id":"missing"})).is_err());
    assert_eq!(
        catalog.activate("team:review", "two files").unwrap(),
        "Review two files"
    );
}

#[test]
fn empty_path_loads_instructions_without_bypassing_resource_or_visibility_rules() {
    let project = tempfile::tempdir().unwrap();
    let p = project.path();
    write(
        p,
        ".agents/skills/visible/SKILL.md",
        "Instructions $ARGUMENTS",
    );
    write(p, ".agents/skills/visible/reference.md", "Reference");
    write(
        p,
        ".agents/skills/hidden/SKILL.md",
        "---\ndisable-model-invocation: true\n---\nHidden",
    );
    let catalog = Catalog::discover(p, p, None);
    let result = catalog
        .read(json!({"id":"visible", "path":"", "arguments":""}))
        .unwrap();
    assert_eq!(result["text"], "Instructions ");
    assert!(result["path"].is_null());
    assert!(result["argument_adjustments"].is_array());
    let result = catalog
        .read(json!({"id":"visible", "path":"./SKILL.md", "arguments":""}))
        .unwrap();
    assert_eq!(result["text"], "Instructions ");
    assert!(result["path"].is_null());
    let result = catalog
        .read(json!({"id":"visible", "path":"SKILL.md", "arguments":"extra"}))
        .unwrap();
    assert_eq!(result["text"], "Instructions extra");
    assert!(result["path"].is_null());
    assert!(result["argument_adjustments"].is_array());
    let resource = catalog
        .read(json!({"id":"visible", "path":"reference.md", "arguments":""}))
        .unwrap();
    assert_eq!(resource["text"], "Reference");
    assert!(resource["argument_adjustments"].is_array());
    assert!(
        catalog
            .read(json!({"id":"visible", "path":"reference.md", "arguments":"nonempty"}))
            .is_err()
    );
    let activated = catalog.activation_id("hidden").unwrap();
    assert!(
        catalog
            .read_activated(json!({"id":"hidden", "path":""}), activated)
            .is_err()
    );
    assert!(
        catalog
            .read_activated(json!({"id":"hidden", "path":"SKILL.md"}), activated)
            .is_err()
    );
}

#[test]
fn uses_yaml_metadata_without_running_directives_and_enforces_both_invocation_flags() {
    let project = tempfile::tempdir().unwrap();
    let p = project.path();
    write(
        p,
        ".claude/skills/manual/SKILL.md",
        "\u{feff}---\r\nname: 'Manual run'\r\ndescription: >-\r\n  Fold one\r\n  with two.\r\nargument-hint: '[name]'\r\ndisable-model-invocation: true\r\nallowed-tools: [Bash, Read]\r\nmetadata: {a: b}\r\n---\r\n$0, $ARGUMENTS[1], $ARGUMENTS\r\n!`touch marker`\r\n",
    );
    write(p, ".claude/skills/manual/reference.md", "reference");
    write(
        p,
        ".agentor/skills/model/SKILL.md",
        "---\nuser-invocable: false\n---\nmodel only",
    );
    write(
        p,
        ".agentor/skills/broken/SKILL.md",
        "---\ndisable-model-invocation: true\ndisable-model-invocation: false\n---\nnot safe",
    );
    let catalog = Catalog::discover(p, p, None);
    assert_eq!(catalog.list(json!({})).unwrap()["skills"], json!(["model"]));
    let users = catalog.list_user();
    assert_eq!(users["skills"], json!(["manual"]));
    assert_eq!(users["metadata"][0]["description"], "Fold one with two.");
    assert_eq!(users["metadata"][0]["argument_hint"], "[name]");
    assert!(!catalog.model_prompt().contains("manual"));
    assert!(catalog.activate("model", "").is_err());
    assert!(catalog.read(json!({"id":"manual"})).is_err());
    assert!(
        catalog
            .read(json!({"id":"manual", "path":"reference.md"}))
            .is_err()
    );
    let expanded = catalog.activate("manual", "'with space' $0").unwrap();
    assert_eq!(
        expanded,
        "with space, $0, 'with space' $0\r\n!`touch marker`\r\n"
    );
    assert!(!p.join("marker").exists());
    let qualified = catalog.activation_id("manual").unwrap();
    assert_eq!(
        catalog
            .read_activated(json!({"id":"manual", "path":"reference.md"}), qualified)
            .unwrap()["text"],
        "reference"
    );
    assert!(
        catalog
            .read_activated(json!({"id":"manual"}), qualified)
            .is_err()
    );
    assert!(
        catalog
            .read_activated(json!({"id":"manual", "path":"reference.md"}), "manual")
            .is_err()
    );
}

#[test]
fn request_paths_and_scopes_gate_model_but_not_user_and_flags_are_rechecked() {
    let project = tempfile::tempdir().unwrap();
    let extra = tempfile::tempdir().unwrap();
    let p = project.path();
    let relative = ".claude/skills/scoped/SKILL.md";
    let path = "app/src/lib.rs";
    write(
        p,
        relative,
        "---\npaths:\n  - 'app/**/*.rs'\n---\nProject\n",
    );
    write(
        extra.path(),
        relative,
        "---\npaths: '**/*.rs'\n---\nExtra\n",
    );
    let catalog = Catalog::discover_scoped(p, p, None, &[extra.path().to_owned()]);
    assert!(catalog.model_prompt().is_empty());
    assert_eq!(catalog.list_user()["total"], 2);
    assert_eq!(
        catalog.activate("scoped", "one").unwrap(),
        "Project\n\n\nARGUMENTS: one"
    );
    let scoped = catalog.with_paths(&[path.into()]);
    assert_eq!(scoped.list(json!({})).unwrap()["skills"], json!(["scoped"]));
    assert_eq!(
        scoped.read(json!({"id":"scoped"})).unwrap()["text"],
        "Project\n"
    );
    let external = catalog.with_paths(&[extra.path().join("file.rs")]);
    assert_eq!(external.list(json!({})).unwrap()["total"], 1);
    assert!(external.read(json!({"id":"scoped"})).is_err());
    write(
        p,
        relative,
        "---\ndisable-model-invocation: true\nuser-invocable: false\n---\nLocked\n",
    );
    assert!(scoped.read(json!({"id":"scoped"})).is_err());
    assert!(catalog.activate("scoped", "").is_err());
}

#[test]
fn pages_metadata_without_loading_bodies_and_bounds_text_reads() {
    let project = tempfile::tempdir().unwrap();
    let p = project.path();
    for n in 0..16 {
        write(
            p,
            &format!(".agentor/skills/Legacy_{n:02}/SKILL.md"),
            "legacy",
        );
    }
    write(
        p,
        ".agents/skills/bad-utf8/SKILL.md",
        b"---\nname: Test\ndescription: Normal\n---\n\xff",
    );
    write(
        p,
        ".agents/skills/large/SKILL.md",
        "a".repeat(TEXT_BYTES + 1),
    );
    let catalog = Catalog::discover(p, p, None);
    let first = catalog.list(json!({})).unwrap();
    assert_eq!(first["next_after"], "Legacy_15");
    let second = catalog.list(json!({"after":first["next_after"]})).unwrap();
    assert_eq!(second["skills"], json!(["bad-utf8", "large"]));
    assert_eq!(second["metadata"][0]["description"], "Normal");
    assert_eq!(second["next_after"], Value::Null);
    assert!(catalog.read(json!({"id":"bad-utf8"})).is_err());
    assert!(catalog.read(json!({"id":"large"})).is_err());
}

#[cfg(unix)]
#[test]
fn resources_never_follow_links_or_escape_the_skill_directory() {
    use std::os::unix::fs::symlink;

    let project = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let p = project.path();
    let skill = p.join(".claude/skills/skill");
    write(p, ".claude/skills/skill/SKILL.md", "Skill body");
    write(p, ".claude/skills/skill/docs/main.md", "Allowed");
    write(p, ".claude/skills/skill/.agentor/local/journal", "Reserved");
    write(p, ".claude/commands/task.md", "task");
    write(outside.path(), "secret", "Secret");
    symlink(outside.path(), skill.join("dir-link")).unwrap();
    symlink(outside.path().join("secret"), skill.join("file-link")).unwrap();
    symlink(&skill, p.join(".claude/skills/linked-skill")).unwrap();
    let catalog = Catalog::discover(p, p, None);
    assert_eq!(
        catalog
            .read(json!({"id":"skill", "path":"docs/main.md"}))
            .unwrap()["text"],
        "Allowed"
    );
    assert!(catalog.read(json!({"id":"linked-skill"})).is_err());
    assert!(
        catalog
            .read(json!({"id":"task", "path":"task.md"}))
            .is_err()
    );
    assert!(
        catalog
            .read(json!({"id":"task", "path":"SKILL.md"}))
            .is_err()
    );
    for path in [
        "nested/SKILL.md",
        "../skill/docs/main.md",
        "dir-link/secret",
        "file-link",
        "docs",
        ".agentor/local/journal",
        "docs\\main.md",
        outside.path().join("secret").to_str().unwrap(),
    ] {
        assert!(
            catalog.read(json!({"id":"skill", "path":path})).is_err(),
            "{path}"
        );
    }
}
