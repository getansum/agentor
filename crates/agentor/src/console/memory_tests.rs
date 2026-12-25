use std::{
    io::{BufReader, Cursor, Read},
    path::Path,
    sync::Arc,
};

use agentor_core::Session;
use agentor_memory::{
    MemoryEntry, MemoryId, MemoryScope, MemorySource, MemoryStore, Provenance, ScopeId,
};
use agentor_tools::Workspace;

use super::*;
use crate::console::{
    run_session,
    tests::{NoModel, handle_fixture},
};

fn insert(store: &MemoryStore, scope: MemoryScope, id: &str, text: &str, time: i64) {
    store
        .insert(&MemoryEntry {
            scope,
            id: MemoryId::new(id).unwrap(),
            text: text.into(),
            provenance: Provenance {
                source: MemorySource::User,
                reference: None,
                recorded_at_unix_ms: time,
            },
        })
        .unwrap();
}

async fn run_commands(directory: &Path, memory: Option<&mut MemoryView>, input: &str) -> String {
    let session = Session::new("fixture".into(), "fixture".into(), Vec::new());
    let workspace = Workspace::new(directory).unwrap();
    let mut output = Vec::new();
    let session = handle_fixture(session, Arc::new(NoModel), &workspace);
    run_session(
        session,
        &workspace,
        "fixture",
        Cursor::new(input),
        &mut output,
        memory,
    )
    .await
    .unwrap();
    String::from_utf8(output).unwrap()
}

#[tokio::test]
async fn memory_commands_are_local_even_when_disabled() {
    let directory = tempfile::tempdir().unwrap();
    let output = run_commands(
        directory.path(),
        None,
        "/memory\n/memory private query\n/exit\n",
    )
    .await;
    assert_eq!(output.matches("Memory is disabled").count(), 2);
    assert!(!output.contains("private query"));
}

#[tokio::test]
async fn memory_view_lists_and_searches_only_the_selected_scope() {
    let directory = tempfile::tempdir().unwrap();
    let database = directory.path().join("memory.sqlite3");
    let store = MemoryStore::open(&database).unwrap();
    let project = ScopeId::new("Project A").unwrap();
    let scope = MemoryScope::Project(project.clone());
    insert(
        &store,
        MemoryScope::User,
        "private",
        "ПРИВЕТ язык: пользователь",
        30,
    );
    insert(
        &store,
        MemoryScope::Project(ScopeId::new("project a").unwrap()),
        "other",
        "ПРИВЕТ язык: другой проект",
        40,
    );
    insert(
        &store,
        MemoryScope::Worktree {
            project,
            worktree: ScopeId::new("main").unwrap(),
        },
        "worktree",
        "ПРИВЕТ язык: рабочее дерево",
        50,
    );
    insert(
        &store,
        scope.clone(),
        "welcome",
        "Привет язык: проект\u{1b}",
        1,
    );
    insert(&store, scope.clone(), "build", "Project build", 2);
    let mut project_memory = MemoryView::open(MemoryOptions {
        database: database.clone(),
        scope,
    })
    .unwrap();
    let output = run_commands(
        directory.path(),
        Some(&mut project_memory),
        "/memory\n/memory  ПРИВЕТ ЯЗЫК  \n/memory no match\n/exit\n",
    )
    .await;
    assert_eq!(output.matches("welcome: Привет язык: проект").count(), 2);
    assert_eq!(output.matches("build: Project build").count(), 1);
    assert!(output.contains("No matching memory entries."));
    for hidden in ["private:", "other:", "worktree:", "\u{1b}"] {
        assert!(!output.contains(hidden));
    }

    let mut user_memory = MemoryView::open(MemoryOptions {
        database,
        scope: MemoryScope::User,
    })
    .unwrap();
    let output = run_commands(directory.path(), Some(&mut user_memory), "/memory\n/exit\n").await;
    assert!(output.contains("private:"));
    assert!(!output.contains("welcome:"));
}

#[test]
fn memory_lists_only_the_latest_entries_up_to_the_limit() {
    let directory = tempfile::tempdir().unwrap();
    let database = directory.path().join("memory.sqlite3");
    let store = MemoryStore::open(&database).unwrap();
    let last = RESULT_LIMIT.get();
    for index in 0..=last {
        insert(
            &store,
            MemoryScope::User,
            &format!("entry-{index}"),
            &format!("text {index}"),
            index.into(),
        );
    }
    let memory = MemoryView::open(MemoryOptions {
        database,
        scope: MemoryScope::User,
    })
    .unwrap();
    let mut output = Vec::new();
    show("", Some(&memory), &mut output).unwrap();
    let output = String::from_utf8(output).unwrap();
    assert_eq!(output.matches("entry-").count(), last as usize);
    assert!(
        output
            .lines()
            .next()
            .unwrap()
            .contains(&format!("entry-{last}:"))
    );
    assert!(!output.contains("entry-0:"));
}

#[test]
fn memory_view_rejects_a_session_database() {
    let directory = tempfile::tempdir().unwrap();
    crate::tools::fixture_environment(directory.path());
    let database = directory.path().join("environment/environment.sqlite3");
    assert!(database.is_file());
    let error = MemoryView::open(MemoryOptions {
        database,
        scope: MemoryScope::User,
    })
    .err()
    .unwrap();
    assert!(matches!(error, MemoryError::NotMemoryDatabase));
}

fn edit_fixture() -> (tempfile::TempDir, MemoryView, MemoryStore, MemoryEntry) {
    let directory = tempfile::tempdir().unwrap();
    let database = directory.path().join("memory.sqlite3");
    let store = MemoryStore::open(&database).unwrap();
    let old = MemoryEntry {
        scope: MemoryScope::Project(ScopeId::new("Project A").unwrap()),
        id: MemoryId::new("entry id").unwrap(),
        text: "Prior observation\n\x1b[2J".into(),
        provenance: Provenance {
            source: MemorySource::Code,
            reference: Some("src/lib.rs".into()),
            recorded_at_unix_ms: 1,
        },
    };
    store.insert(&old).unwrap();
    let view = MemoryView::open(MemoryOptions {
        database,
        scope: old.scope.clone(),
    })
    .unwrap();
    (directory, view, store, old)
}

#[tokio::test]
async fn deletes_only_the_confirmed_entry_in_the_selected_scope() {
    let (directory, mut view, store, old) = edit_fixture();
    insert(&store, MemoryScope::User, old.id.as_str(), "Other scope", 2);
    let output = run_commands(
        directory.path(),
        Some(&mut view),
        "/memory-delete entry id\nno\n/memory-delete entry id\nyes\n/exit\n",
    )
    .await;
    assert_eq!(output.matches("Current memory entry").count(), 2);
    assert!(output.contains("Memory deletion cancelled."));
    assert!(output.contains("Memory deleted."));
    assert!(store.get(&old.scope, &old.id).unwrap().is_none());
    assert!(store.get(&MemoryScope::User, &old.id).unwrap().is_some());
}

#[tokio::test]
async fn consolidation_previews_both_entries_and_retires_only_the_confirmed_observation() {
    let (directory, mut view, store, old) = edit_fixture();
    insert(
        &store,
        old.scope.clone(),
        "current",
        "Current user correction",
        2,
    );
    let other_scope = MemoryScope::Project(ScopeId::new("project a").unwrap());
    insert(
        &store,
        other_scope.clone(),
        old.id.as_str(),
        "Private neighbor",
        3,
    );
    let output = run_commands(
        directory.path(),
        Some(&mut view),
        concat!(
            "/memory-consolidate [\"current\", \"entry id\"]\nno\n",
            "/memory-consolidate [\"current\", \"entry id\"]\nyes\n",
            "/memory Prior observation\n/exit\n",
        ),
    )
    .await;
    assert!(output.contains("Keep this entry:"));
    assert!(output.contains("Current user correction"));
    assert!(output.contains("Retire this observation:"));
    assert!(output.contains("Prior observation"));
    assert!(output.contains("Memory consolidation cancelled."));
    assert!(output.contains("Memory consolidated."));
    assert!(output.contains("No matching memory entries."));
    assert!(!output.contains("Private neighbor"));
    assert!(store.get(&old.scope, &old.id).unwrap().is_none());
    assert!(store.get(&other_scope, &old.id).unwrap().is_some());
    assert_eq!(store.search(&old.scope, "", RESULT_LIMIT).unwrap().len(), 1);
}

#[test]
fn consolidation_preserves_concurrent_user_edits_and_deletions() {
    for (change_retained, delete) in [(true, true), (false, true), (true, false), (false, false)] {
        let (_directory, view, store, old) = edit_fixture();
        insert(
            &store,
            old.scope.clone(),
            "current",
            "Current user correction",
            2,
        );
        let current_id = MemoryId::new("current").unwrap();
        let changed_id = if change_retained {
            &current_id
        } else {
            &old.id
        };
        let mut edited = store.get(&old.scope, changed_id).unwrap().unwrap();
        edited.text = "Concurrent user correction".into();
        edited.provenance.source = MemorySource::User;
        let mut input = BufReader::new(ConfirmAfter {
            action: Some(|| {
                if delete {
                    assert!(store.delete(&old.scope, changed_id).unwrap());
                } else {
                    assert!(store.update(&edited).unwrap());
                }
            }),
            response: Cursor::new(b"yes\n"),
        });
        let mut output = Vec::new();
        consolidate_command(
            r#"["current", "entry id"]"#,
            Some(&view),
            &mut input,
            &mut output,
        )
        .unwrap();
        assert!(
            String::from_utf8(output)
                .unwrap()
                .contains("changed or was deleted")
        );
        assert_eq!(
            store.get(&old.scope, changed_id).unwrap(),
            (!delete).then_some(edited)
        );
        if change_retained {
            assert_eq!(store.get(&old.scope, &old.id).unwrap(), Some(old));
        } else {
            assert!(store.get(&old.scope, &current_id).unwrap().is_some());
        }
    }
}

#[test]
fn consolidation_rejects_protected_oversized_and_missing_entries_without_confirmation() {
    let (_directory, view, store, old) = edit_fixture();
    insert(&store, old.scope.clone(), "user", "User statement", 2);
    insert(&store, old.scope.clone(), "large", &"x".repeat(4097), 2);
    for (argument, message) in [
        (r#"["entry id", "user"]"#, "only retire model observations"),
        (
            r#"["large", "entry id"]"#,
            "fit the consolidation preview limits",
        ),
        (r#"["missing", "entry id"]"#, "Both entries must exist"),
        (
            r#"["entry id", "entry id"]"#,
            "requires two different memory IDs",
        ),
    ] {
        let mut input = Cursor::new("yes\n");
        let mut output = Vec::new();
        consolidate_command(argument, Some(&view), &mut input, &mut output).unwrap();
        assert_eq!(input.position(), 0);
        assert!(String::from_utf8(output).unwrap().contains(message));
        assert_eq!(store.get(&old.scope, &old.id).unwrap().as_ref(), Some(&old));
    }
}

#[test]
fn memory_add_stores_both_argument_forms_in_the_exact_scope_with_user_provenance() {
    let (_directory, view, store, old) = edit_fixture();
    insert(&store, MemoryScope::User, "build", "Private build", 2);
    let other_project = MemoryScope::Project(ScopeId::new("project a").unwrap());
    for (argument, id, text) in [
        ("  build\t  Rust workspace  ", "build", "Rust workspace  "),
        (
            r#"[" spaced ID ", "  Привет\nстрока  "]"#,
            " spaced ID ",
            "  Привет\nстрока  ",
        ),
    ] {
        let mut output = Vec::new();
        add_command(argument, Some(&view), &mut output).unwrap();
        assert!(String::from_utf8(output).unwrap().contains("Memory added."));

        let id = MemoryId::new(id).unwrap();
        let added = store.get(&old.scope, &id).unwrap().unwrap();
        assert_eq!(added.text, text);
        assert_eq!(added.provenance.source, MemorySource::User);
        assert_eq!(added.provenance.reference, None);
        assert!(added.provenance.recorded_at_unix_ms > old.provenance.recorded_at_unix_ms);
        assert!(store.get(&other_project, &id).unwrap().is_none());
    }
    assert_eq!(
        store
            .get(&MemoryScope::User, &MemoryId::new("build").unwrap())
            .unwrap()
            .unwrap()
            .text,
        "Private build"
    );
}

#[test]
fn memory_add_reports_duplicate_id_or_text_without_overwriting() {
    let (_directory, view, store, old) = edit_fixture();
    let duplicate_text = serde_json::to_string(&("different-id", &old.text)).unwrap();
    for argument in [r#"["entry id", "different text"]"#, &duplicate_text] {
        let mut output = Vec::new();
        add_command(argument, Some(&view), &mut output).unwrap();
        let output = String::from_utf8(output).unwrap();
        assert!(output.contains("same ID or text already exists in this scope"));
        assert!(!output.contains("Memory added."));
        assert_eq!(
            store.search(&old.scope, "", RESULT_LIMIT).unwrap(),
            std::slice::from_ref(&old)
        );
    }
}

#[test]
fn memory_add_rejects_disabled_memory_and_invalid_arguments() {
    let (_directory, view, store, old) = edit_fixture();
    let mut output = Vec::new();
    add_command("build Rust workspace", None, &mut output).unwrap();
    assert!(String::from_utf8(output).unwrap().contains(DISABLED));

    for (argument, message) in [
        ("missing-text", "Usage: /memory-add"),
        (r#"["id", "  "]"#, "Usage: /memory-add"),
        (r#"["id", "text", "extra"]"#, "Usage: /memory-add"),
        (r#"["", "text"]"#, "memory ID must be nonempty"),
        (r#"["id", "text\u0000"]"#, "memory text must contain"),
    ] {
        let mut output = Vec::new();
        add_command(argument, Some(&view), &mut output).unwrap();
        assert!(String::from_utf8(output).unwrap().contains(message));
    }
    assert_eq!(store.search(&old.scope, "", RESULT_LIMIT).unwrap(), [old]);
}

#[test]
fn confirmed_memory_edit_preserves_exact_scope_and_records_user_provenance() {
    let (_directory, mut view, store, old) = edit_fixture();
    insert(&store, MemoryScope::User, old.id.as_str(), "Private", 2);
    let mut input = Cursor::new("yes\r\nnext command\n");
    let mut output = Vec::new();
    let replacement = "  Исправление пользователя  ";
    edit(
        &old.id,
        replacement,
        Some(&mut view),
        &mut input,
        &mut output,
    )
    .unwrap();

    assert_eq!(input.position(), 5);
    let output = String::from_utf8(output).unwrap();
    let current = output.find("Prior observation").unwrap();
    let proposed = output.find(replacement).unwrap();
    let prompt = output.find("Type yes").unwrap();
    assert!(current < proposed && proposed < prompt);
    assert!(output.contains("src/lib.rs"));
    assert!(output.contains("Memory updated."));
    assert!(!output.contains(['\x1b', '\r']));

    let revised = store.get(&old.scope, &old.id).unwrap().unwrap();
    assert_eq!(revised.text, replacement);
    assert_eq!(revised.provenance.source, MemorySource::User);
    assert_eq!(revised.provenance.reference, None);
    assert!(revised.provenance.recorded_at_unix_ms > old.provenance.recorded_at_unix_ms);
    assert_eq!(
        store
            .search(&old.scope, "ИСПРАВЛЕНИЕ", RESULT_LIMIT)
            .unwrap(),
        [revised]
    );
    assert_eq!(
        store
            .get(&MemoryScope::User, &old.id)
            .unwrap()
            .unwrap()
            .text,
        "Private"
    );
}

#[tokio::test]
async fn console_edits_a_memory_id_with_spaces_after_confirmation() {
    let (directory, mut view, store, old) = edit_fixture();
    let output = run_commands(
        directory.path(),
        Some(&mut view),
        "/memory-edit [\"entry id\", \"new text\"]\nyes\n/memory new text\n/exit\n",
    )
    .await;
    assert!(output.contains("Memory updated."));
    assert!(output.contains("entry id: new text"));
    assert_eq!(
        store.get(&old.scope, &old.id).unwrap().unwrap().text,
        "new text"
    );
}

#[test]
fn memory_edit_requires_explicit_completed_confirmation() {
    let (_directory, mut view, store, old) = edit_fixture();
    for response in ["", "\n", "no\n", "y\n", "yes please\n", "yes"] {
        let mut output = Vec::new();
        edit(
            &old.id,
            "replacement",
            Some(&mut view),
            &mut Cursor::new(response),
            &mut output,
        )
        .unwrap();
        assert!(
            String::from_utf8(output)
                .unwrap()
                .contains("Memory edit cancelled.")
        );
        assert_eq!(store.get(&old.scope, &old.id).unwrap().as_ref(), Some(&old));
    }
}

#[test]
fn disabled_or_missing_memory_edit_does_not_read_confirmation() {
    let (_directory, mut view, store, old) = edit_fixture();
    let other_scope_id = MemoryId::new("only-user").unwrap();
    insert(
        &store,
        MemoryScope::User,
        other_scope_id.as_str(),
        "Private",
        2,
    );

    for (memory, message) in [(None, DISABLED), (Some(&mut view), NOT_FOUND)] {
        let mut input = Cursor::new("yes\n");
        let mut output = Vec::new();
        edit(
            &other_scope_id,
            "replacement",
            memory,
            &mut input,
            &mut output,
        )
        .unwrap();
        assert_eq!(input.position(), 0);
        let output = String::from_utf8(output).unwrap();
        assert!(output.contains(message));
        assert!(!output.contains("Private"));
    }
    assert_eq!(store.get(&old.scope, &old.id).unwrap().as_ref(), Some(&old));
    assert_eq!(
        store
            .get(&MemoryScope::User, &other_scope_id)
            .unwrap()
            .unwrap()
            .text,
        "Private"
    );
}

struct ConfirmAfter<F> {
    action: Option<F>,
    response: Cursor<&'static [u8]>,
}

impl<F: FnOnce()> Read for ConfirmAfter<F> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if let Some(action) = self.action.take() {
            action();
        }
        self.response.read(buffer)
    }
}

#[test]
fn memory_edit_reports_conflict_or_removal_during_confirmation() {
    let (_directory, mut view, store, mut expected) = edit_fixture();
    for (remove, message) in [(false, "Memory entry changed"), (true, NOT_FOUND)] {
        let mut current = expected.clone();
        current.provenance.recorded_at_unix_ms += 1;
        let mut input = BufReader::new(ConfirmAfter {
            action: Some(|| {
                if remove {
                    assert!(store.delete(&expected.scope, &expected.id).unwrap());
                } else {
                    assert!(store.update(&current).unwrap());
                }
            }),
            response: Cursor::new(b"yes\n"),
        });
        let mut output = Vec::new();
        edit(
            &expected.id,
            "replacement",
            Some(&mut view),
            &mut input,
            &mut output,
        )
        .unwrap();
        let output = String::from_utf8(output).unwrap();
        assert!(output.contains("Prior observation"));
        assert!(output.contains(message));
        assert!(!output.contains("Memory updated."));
        assert_eq!(
            store.get(&expected.scope, &expected.id).unwrap().as_ref(),
            (!remove).then_some(&current)
        );
        expected = current;
    }
}
