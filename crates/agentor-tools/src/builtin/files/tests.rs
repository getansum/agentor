use super::*;
use std::fs;

fn fixture(text: &str) -> (tempfile::TempDir, Workspace, Snapshots) {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("file"), text).unwrap();
    let workspace = Workspace::new(dir.path()).unwrap();
    (dir, workspace, Snapshots::default())
}

fn edit(state: &mut Snapshots, workspace: &Workspace, changes: Value) -> Result<(), Value> {
    let args = json!({"path":"file","changes":changes});
    state
        .edit(
            workspace,
            args,
            Editing {
                format: EditFormat::Exact,
                ..Editing::default()
            },
        )
        .map(|_| ())
        .map_err(|e| {
            crate::builtin::argument_error(e.as_ref())
                .or_else(|| file_error("edit", Some("file"), e.as_ref()))
                .unwrap()
        })
}

#[test]
fn ordinary_cursor_preserves_utf8_and_end_bound() {
    let body = "途".repeat(VIEW_BYTES);
    let (_dir, workspace, mut state) = fixture(&format!("header\n{body}\r\nsecret"));
    let mut args = json!({"path":"file","start_line":2,"end_line":2});
    let mut text = String::new();
    for _ in 0..5 {
        let page = state
            .read(&workspace, args, false, EditFormat::Exact)
            .unwrap();
        text.push_str(page["lines"][0]["text"].as_str().unwrap());
        let Some(next) = page.get("next_args") else {
            break;
        };
        assert_eq!(
            next,
            &json!({"path":"file","start_line":2,"end_line":2,"start_byte":text.len()})
        );
        args = next.clone();
    }
    assert_eq!(text, body);
    for offset in [1, body.len() + 3] {
        assert!(
            state
                .read(
                    &workspace,
                    json!({"path":"file","start_line":2,"start_byte":offset}),
                    false,
                    EditFormat::Exact
                )
                .is_err()
        );
    }
}

#[tokio::test]
async fn partial_batch_uses_filtered_suggestions_and_reusable_cursor() {
    let (dir, workspace, mut state) = fixture(&"é".repeat(40_000));
    fs::write(dir.path().join("file-private"), "hidden").unwrap();
    let workspace = workspace
        .for_file_tools()
        .with_path_filter(|path| !path.ends_with("file-private"));
    let batch = read_batch(
        &workspace,
        json!({"paths":["file-missing","file"],"end_line":1}),
    )
    .await
    .unwrap();
    assert_eq!(batch["partial"], true);
    let failure = &batch["results"][0];
    assert_eq!(failure["code"], "not_found");
    assert_eq!(failure["suggestions"], json!(["file"]));
    let next = batch["results"][1]["result"]["next_args"].clone();
    assert_eq!(next["start_line"], 1);
    assert_eq!(next["start_byte"], BATCH_FILE_BYTES);
    let page = state
        .read(&workspace, next, false, EditFormat::Exact)
        .unwrap();
    assert_eq!(page["lines"][0]["byte_offset"], BATCH_FILE_BYTES);
}

#[tokio::test]
async fn partial_batch_counts_duplicate_failures_only_in_returned_rows() {
    let (_dir, workspace, _) = fixture("ok\n");
    let paths = ["missing", "file", "missing", "file"];
    let batch = read_batch(&workspace, json!({"paths":paths}))
        .await
        .unwrap();
    assert_eq!(batch["partial"], true);
    assert_eq!(batch["failed"], 2);
    assert_eq!(batch["results"][0]["code"], "not_found");
    assert_eq!(batch["results"][2], batch["results"][0]);

    let tail = read_batch(&workspace, json!({"paths":paths,"offset":3}))
        .await
        .unwrap();
    assert_eq!(tail["partial"], false);
    assert_eq!(tail["failed"], 0);
    assert_eq!(tail["results"][0]["result"]["lines"][0]["text"], "ok");
}

#[test]
fn implicit_ranges_never_bridge_gaps_or_pending_reads() {
    let (dir, workspace, mut state) = fixture("a\nb\nc\n");
    for line in [3, 1] {
        state
            .read(
                &workspace,
                json!({"path":"file","start_line":line,"end_line":line}),
                true,
                EditFormat::Exact,
            )
            .unwrap();
    }
    let changes = json!([{"old":"a","new":"A"},{"old":"c","new":"C"}]);
    assert_eq!(
        edit(&mut state, &workspace, changes.clone()).unwrap_err()["code"],
        "snapshot_unavailable"
    );
    state.expose_reads();
    state
        .read(
            &workspace,
            json!({"path":"file","start_line":2,"end_line":2}),
            true,
            EditFormat::Exact,
        )
        .unwrap();
    let err = edit(
        &mut state,
        &workspace,
        json!([{"old":"a\nb\nc","new":"danger"}]),
    )
    .unwrap_err();
    assert_eq!(err["reason"], "outside_snapshot");
    assert_eq!(
        edit(
            &mut state,
            &workspace,
            json!([{"old":"a","new":"A"},{"old":"c"}])
        )
        .unwrap_err()["field"],
        "changes[1].new"
    );
    edit(&mut state, &workspace, changes).unwrap();
    assert_eq!(
        fs::read_to_string(dir.path().join("file")).unwrap(),
        "A\nb\nC\n"
    );
}

#[test]
fn new_version_does_not_inherit_old_ranges() {
    let (dir, workspace, mut state) = fixture("a\nb");
    for line in [1, 2] {
        state
            .read(
                &workspace,
                json!({"path":"file","start_line":line,"end_line":line}),
                true,
                EditFormat::Exact,
            )
            .unwrap();
        state.expose_reads();
        if line == 1 {
            fs::write(dir.path().join("file"), "x\nb").unwrap();
        }
    }
    assert_eq!(
        edit(&mut state, &workspace, json!([{"old":"x","new":"danger"}])).unwrap_err()["reason"],
        "outside_snapshot"
    );
}

#[test]
fn ambiguous_context_uses_only_displayed_snapshot_lines_and_anchor_is_strict() {
    let (dir, workspace, mut state) = fixture("key visible\nkey hidden\n");
    state
        .read(
            &workspace,
            json!({"path":"file","end_line":1}),
            true,
            EditFormat::Exact,
        )
        .unwrap();
    state.expose_reads();
    let err = edit(&mut state, &workspace, json!([{"old":"key","new":"K"}])).unwrap_err();
    assert_eq!(err["context"], json!([{"line":1,"text":"key visible\n"}]));
    assert!(!err.to_string().contains("hidden"));
    let err = edit(
        &mut state,
        &workspace,
        json!([{"old":"key","new":"K","at_line":3}]),
    )
    .unwrap_err();
    assert_eq!(err["reason"], "match_not_found");
    for bad in [Value::Null, json!(0)] {
        let invalid = edit(
            &mut state,
            &workspace,
            json!([{"old":"visible","new":"danger","at_line":bad}]),
        )
        .unwrap_err();
        assert_eq!(invalid["field"], "changes[0].at_line");
    }
    edit(
        &mut state,
        &workspace,
        json!([{"old":"key","new":"K","at_line":1}]),
    )
    .unwrap();
    assert_eq!(
        fs::read_to_string(dir.path().join("file")).unwrap(),
        "K visible\nkey hidden\n"
    );
}

#[test]
fn repeated_patch_targets_report_original_indices_and_check_before_publication() {
    let (dir, workspace, mut state) = fixture("key\nkey\nkey key\n");
    let id = state
        .read(
            &workspace,
            json!({"path":"file","for_edit":true}),
            true,
            EditFormat::Exact,
        )
        .unwrap()["snapshot_id"]
        .clone();
    let mut args = json!({"files":[
        {"path":"file","snapshot_id":id,"changes":[{"old":"key","new":"A","at_line":1}]},
        {"path":"file","snapshot_id":id,"changes":[{"old":"key","new":"B","at_line":3}]}
    ]});
    let err = state.apply_patch(&workspace, args.clone()).err().unwrap();
    let data = file_error("apply_patch", None, err.as_ref()).unwrap();
    assert_eq!(data["field"], "files[1].changes[0]");
    assert_eq!(data["reason"], "ambiguous_match");
    assert_eq!(
        fs::read_to_string(dir.path().join("file")).unwrap(),
        "key\nkey\nkey key\n"
    );
    args["files"][1]["changes"][0]["at_line"] = json!(2);
    state.apply_patch(&workspace, args).unwrap();
    assert_eq!(
        fs::read_to_string(dir.path().join("file")).unwrap(),
        "A\nB\nkey key\n"
    );
}
