#![cfg(feature = "builtin")]

use std::{fs, io::Read};

use agentor_tools::{
    MutationError, Workspace,
    builtin::{Editing, Outcome, State, Tool, Versions},
};
use serde_json::{Value, json};

async fn invoke(state: &mut State, workspace: &Workspace, tool: Tool, args: Value) -> Outcome {
    try_invoke(state, workspace, tool, args)
        .await
        .unwrap_or_else(|error| panic!("{} failed: {error}", tool.name()))
}

async fn try_invoke(
    state: &mut State,
    workspace: &Workspace,
    tool: Tool,
    args: Value,
) -> Result<Outcome, Box<dyn std::error::Error>> {
    state
        .invoke(workspace, tool, args, Editing::default(), true, || {
            unreachable!("file operations do not need tool discovery")
        })
        .await
}

async fn patch(state: &mut State, workspace: &Workspace) -> Vec<Value> {
    let mut files = Vec::new();
    for i in 0..12 {
        let path = format!("file-{i}.txt");
        fs::write(workspace.root().join(&path), "old\nhidden\n")
            .unwrap_or_else(|error| panic!("could not initialize {path}: {error}"));
        let Outcome::Data(read) = invoke(
            state,
            workspace,
            Tool::Read,
            json!({"path":path,"end_line":1}),
        )
        .await
        else {
            panic!("expected read result");
        };
        assert_eq!(read["lines"][0]["text"], "old");
        files.push(json!({"path":path,"changes":[{"old":"old","new":"new"}]}));
    }
    files
}

#[tokio::test]
async fn patch_publishes_many_files_with_history_versions() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(dir.path()).unwrap();
    let mut state = State::default();
    let files = patch(&mut state, &workspace).await;
    let Outcome::Batch(mutations, status) = invoke(
        &mut state,
        &workspace,
        Tool::ApplyPatch,
        json!({"files":files}),
    )
    .await
    else {
        panic!("expected a patch batch");
    };
    let paths: Vec<_> = files.iter().map(|entry| &entry["path"]).collect();
    assert_eq!(status["status"], "applied");
    assert_eq!(status["written"], json!(paths));
    assert_eq!(mutations.len(), files.len());
    for mutation in mutations {
        assert_eq!(
            fs::read(dir.path().join(mutation.path)).unwrap(),
            b"new\nhidden\n"
        );
        let Versions::Streamed(mut before, mut after) = mutation.versions else {
            panic!("missing history versions");
        };
        let mut bytes = Vec::new();
        before.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, b"old\nhidden\n");
        bytes.clear();
        after.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, b"new\nhidden\n");
    }
}

#[tokio::test]
async fn patch_keeps_external_changes_and_writes_nothing_when_one_file_diverged() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(dir.path()).unwrap();
    let mut state = State::default();
    let mut files = patch(&mut state, &workspace).await;
    files.rotate_left(1);
    // Bytes outside the replaced text are the live file's business, not the patch's.
    fs::write(dir.path().join("file-0.txt"), "old\nuser edit\n").unwrap();
    let Outcome::Batch(_, status) = invoke(
        &mut state,
        &workspace,
        Tool::ApplyPatch,
        json!({"files":files}),
    )
    .await
    else {
        panic!("expected a patch batch");
    };
    assert_eq!(status["status"], "applied");
    assert_eq!(
        fs::read(dir.path().join("file-0.txt")).unwrap(),
        b"new\nuser edit\n"
    );

    // A replaced fragment that no longer exists rejects the whole patch before any write.
    let mut files = patch(&mut state, &workspace).await;
    files.rotate_left(1);
    fs::write(dir.path().join("file-0.txt"), "renamed\nhidden\n").unwrap();
    let Err(error) = try_invoke(
        &mut state,
        &workspace,
        Tool::ApplyPatch,
        json!({"files":files}),
    )
    .await
    else {
        panic!("expected a rejected replacement");
    };
    let failure = agentor_tools::builtin::file_error("apply_patch", None, error.as_ref()).unwrap();
    assert_eq!(failure["code"], "invalid_replacement");
    assert_eq!(failure["reason"], "match_not_found");
    // Nothing in the file is close to the fragment.
    assert!(failure.get("nearest").is_none());
    assert_eq!(failure["path"], "file-0.txt");
    assert_eq!(failure["file_index"], files.len() - 1);
    for i in 0..files.len() {
        let expected = if i == 0 {
            b"renamed\nhidden\n".as_slice()
        } else {
            // `patch` reinitialized every file; a rejected patch writes none.
            b"old\nhidden\n".as_slice()
        };
        assert_eq!(
            fs::read(dir.path().join(format!("file-{i}.txt"))).unwrap(),
            expected
        );
    }
}

#[tokio::test]
async fn edits_and_replacements_need_no_reread_within_or_across_turns() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(dir.path()).unwrap();
    let mut state = State::default();
    fs::write(dir.path().join("file.txt"), "old\nhidden\n").unwrap();
    // Text that was never displayed can be replaced as long as it matches once.
    invoke(
        &mut state,
        &workspace,
        Tool::Edit,
        json!({"path":"file.txt","changes":[{"old":"hidden","new":"shown"}]}),
    )
    .await;
    // The session produced the current bytes, so it can replace the whole file.
    invoke(
        &mut state,
        &workspace,
        Tool::Write,
        json!({"path":"file.txt","text":"rewritten\n"}),
    )
    .await;
    // An external change makes the known version stale until the file is read again.
    fs::write(dir.path().join("file.txt"), "external\n").unwrap();
    let Err(error) = try_invoke(
        &mut state,
        &workspace,
        Tool::Write,
        json!({"path":"file.txt","text":"mine\n"}),
    )
    .await
    else {
        panic!("expected a stale write");
    };
    assert!(matches!(
        error.downcast_ref(),
        Some(MutationError::StaleRead)
    ));
    let Outcome::Data(_) = invoke(
        &mut state,
        &workspace,
        Tool::Read,
        json!({"path":"file.txt"}),
    )
    .await
    else {
        panic!("expected read result");
    };
    invoke(
        &mut state,
        &workspace,
        Tool::Write,
        json!({"path":"file.txt","text":"mine\n"}),
    )
    .await;
    assert_eq!(fs::read(dir.path().join("file.txt")).unwrap(), b"mine\n");
}
