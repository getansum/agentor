#![cfg(feature = "builtin")]

use std::{fs, io::Read};

use agentor_config::EditFormat;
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
    let editing = Editing {
        format: EditFormat::Exact,
        ..Editing::default()
    };
    state
        .invoke(workspace, tool, args, editing, true, || {
            unreachable!("file operations do not need tool discovery")
        })
        .await
}

async fn read_patch(state: &mut State, workspace: &Workspace) -> Vec<Value> {
    let mut files = Vec::new();
    for i in 0..12 {
        let path = format!("file-{i}.txt");
        fs::write(workspace.root().join(&path), "old\nhidden\n")
            .unwrap_or_else(|error| panic!("could not initialize {path}: {error}"));
        let Outcome::Data(read) = invoke(
            state,
            workspace,
            Tool::Read,
            json!({"path":path,"for_edit":true,"end_line":1}),
        )
        .await
        else {
            panic!("expected read result");
        };
        assert_eq!(read["text"], "old\n");
        files.push(json!({"path":path,"snapshot_id":read["snapshot_id"],
            "changes":[{"old":"old","new":"new"}]}));
    }
    files
}

#[tokio::test]
async fn patch_publishes_more_than_eight_separately_read_files_with_history_versions() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(dir.path()).unwrap();
    let mut state = State::default();
    let files = read_patch(&mut state, &workspace).await;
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
async fn patch_conflict_in_last_evicted_base_leaves_every_target_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(dir.path()).unwrap();
    let mut state = State::default();
    let mut files = read_patch(&mut state, &workspace).await;
    files.rotate_left(1);
    // Change bytes outside the displayed range, leaving the requested old text intact.
    fs::write(dir.path().join("file-0.txt"), "old\nuser edit\n").unwrap();
    let Err(error) = try_invoke(
        &mut state,
        &workspace,
        Tool::ApplyPatch,
        json!({"files":files}),
    )
    .await
    else {
        panic!("expected stale read");
    };
    assert!(matches!(
        error.source().and_then(|cause| cause.downcast_ref()),
        Some(MutationError::StaleRead)
    ));
    let failure = agentor_tools::builtin::file_error("apply_patch", None, error.as_ref()).unwrap();
    assert_eq!(failure["code"], "stale_read");
    assert_eq!(failure["path"], "file-0.txt");
    assert_eq!(failure["file_index"], files.len() - 1);
    assert_eq!(
        fs::read(dir.path().join("file-0.txt")).unwrap(),
        b"old\nuser edit\n"
    );
    for i in 1..files.len() {
        assert_eq!(
            fs::read(dir.path().join(format!("file-{i}.txt"))).unwrap(),
            b"old\nhidden\n"
        );
    }
}

#[tokio::test]
async fn evicted_base_cannot_edit_unseen_bytes_or_cross_turns() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(dir.path()).unwrap();
    let mut state = State::default();
    let mut files = read_patch(&mut state, &workspace).await;
    files[0]["changes"][0]["old"] = json!("hidden");
    let Err(error) = try_invoke(
        &mut state,
        &workspace,
        Tool::ApplyPatch,
        json!({"files":[files[0]]}),
    )
    .await
    else {
        panic!("expected rejection of undisplayed bytes");
    };
    assert!(
        error
            .to_string()
            .contains("outside the displayed snapshot range")
    );

    files[0]["changes"][0]["old"] = json!("old");
    state.reset_turn();
    let Err(error) = try_invoke(
        &mut state,
        &workspace,
        Tool::ApplyPatch,
        json!({"files":[files[0]]}),
    )
    .await
    else {
        panic!("expected an unavailable snapshot");
    };
    assert!(error.to_string().contains("snapshot unavailable"));
    assert_eq!(
        fs::read(dir.path().join("file-0.txt")).unwrap(),
        b"old\nhidden\n"
    );
}
