use super::*;
use std::fs;

fn fixture(text: &str) -> (tempfile::TempDir, Workspace, Files) {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("file"), text).unwrap();
    let workspace = Workspace::new(dir.path()).unwrap();
    (dir, workspace, Files::default())
}

fn edit(state: &mut Files, workspace: &Workspace, changes: Value) -> Result<Value, Value> {
    state
        .edit(
            workspace,
            json!({"path":"file","changes":changes}),
            Editing::default(),
        )
        .map(|mutation| mutation.into_output())
        .map_err(|e| {
            crate::builtin::argument_error(e.as_ref())
                .or_else(|| file_error("edit", Some("file"), e.as_ref()))
                .unwrap()
        })
}

fn read(state: &mut Files, workspace: &Workspace, args: Value) -> Value {
    state
        .read(workspace, args, true, EditFormat::Exact)
        .unwrap()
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
        assert!(page.get("edit_ready").is_none());
        assert!(page.get("snapshot_id").is_none());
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
    assert!(
        state
            .read(
                &workspace,
                json!({"path":"file","for_edit":true}),
                false,
                EditFormat::Exact
            )
            .is_err()
    );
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

#[tokio::test]
async fn batch_pages_original_request_order_and_keeps_each_file_cursor() {
    let dir = tempfile::tempdir().unwrap();
    let body = format!("{}\n{}\n", "é".repeat(10_000), "\t".repeat(60_000));
    for name in ["first", "second"] {
        std::fs::write(dir.path().join(name), &body).unwrap();
    }
    let workspace = Workspace::new(dir.path()).unwrap();
    let regular = format!("{}\n", "é".repeat(14_000)).repeat(2);
    std::fs::write(dir.path().join("large"), regular).unwrap();
    let paths = ["first", "missing", "first", "large", "second"];
    let mut offset = 0;
    let mut results = Vec::new();
    loop {
        let page = read_batch(&workspace, json!({"paths":paths,"offset":offset}))
            .await
            .unwrap();
        assert!(page.to_string().len() < 64 * 1024);
        let rows = page["results"].as_array().unwrap();
        assert!(!rows.is_empty());
        results.extend(rows.iter().cloned());
        let Some(next) = page["next_offset"].as_u64() else {
            break;
        };
        assert_eq!(next, offset + rows.len() as u64);
        offset = next;
    }
    assert!(offset > 0);
    assert_eq!(results.len(), paths.len());
    assert_eq!(results[0], results[2]);
    for (row, path) in results.iter().zip(paths) {
        assert_eq!(row["path"], path);
        if path == "missing" {
            assert!(row["error"].is_string());
        } else if path != "large" {
            assert_eq!(row["result"]["next_args"]["start_line"], 1);
            assert_eq!(row["result"]["lines"][0]["number"], 1);
            assert_eq!(row["result"]["lines"][0]["truncated"], true);
        }
    }
}

#[test]
fn a_partial_page_reports_the_length_of_the_file() {
    let (_dir, workspace, mut state) = fixture(&"line\n".repeat(1900));
    for format in [EditFormat::Exact, EditFormat::Hashline] {
        let mut page = |args| state.read(&workspace, args, true, format).unwrap();
        assert_eq!(page(json!({"path":"file"}))["total_lines"], 1900);
        let middle = page(json!({"path":"file","start_line":5,"end_line":6}));
        assert_eq!(middle["total_lines"], 1900);
        let past = page(json!({"path":"file","start_line":1901}));
        assert_eq!(
            (&past["lines"], &past["total_lines"]),
            (&json!([]), &json!(1900))
        );
        assert_eq!(
            page(json!({"path":"file","start_line":2_000}))["total_lines"],
            1900
        );
        let tail = page(json!({"path":"file","start_line":1890}));
        assert!(tail.get("total_lines").is_none());
    }
}

#[tokio::test]
async fn batch_page_is_bounded_by_the_text_the_model_sees() {
    let dir = tempfile::tempdir().unwrap();
    // Tabs double in JSON but not in the page shown to the model.
    let body = format!("{}\n", "\t".repeat(99)).repeat(300);
    let paths: Vec<_> = (0..6).map(|n| format!("file{n}")).collect();
    for path in &paths {
        fs::write(dir.path().join(path), &body).unwrap();
    }
    let workspace = Workspace::new(dir.path()).unwrap();
    let page = read_batch(&workspace, json!({"paths":paths}))
        .await
        .unwrap();
    let rows = page["results"].as_array().unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(page["next_offset"], 3);
    for row in rows {
        assert_eq!(row["result"]["total_lines"], 300);
        let text: usize = row["result"]["lines"]
            .as_array()
            .unwrap()
            .iter()
            .map(|line| line["text"].as_str().unwrap().len())
            .sum();
        assert_eq!(text, BATCH_FILE_BYTES);
    }
}

#[test]
fn read_next_args_continue_a_line_page_without_widening_the_range() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("file"), "line\n".repeat(VIEW_LINES + 2)).unwrap();
    let workspace = Workspace::new(dir.path()).unwrap();
    let mut state = Files::default();
    let end = VIEW_LINES + 1;
    let page = read(
        &mut state,
        &workspace,
        json!({"path":"file","end_line":end}),
    );
    let next = &page["next_args"];
    assert_eq!(next["start_line"], end);
    assert_eq!(next["end_line"], end);
    assert!(next.get("start_byte").is_none());
    let last = read(&mut state, &workspace, next.clone());
    assert!(last.get("next_args").is_none());
    assert_eq!(last["lines"][0]["number"], end);
}

#[test]
fn edit_needs_no_prior_read_and_matches_the_whole_file() {
    let (dir, workspace, mut state) = fixture("a\nb\nc\n");
    edit(
        &mut state,
        &workspace,
        json!([{"old":"a","new":"A"},{"old":"c","new":"C"}]),
    )
    .unwrap();
    assert_eq!(
        fs::read_to_string(dir.path().join("file")).unwrap(),
        "A\nb\nC\n"
    );
    // Later edits to the same path apply to the live file.
    edit(&mut state, &workspace, json!([{"old":"A","new":"a"}])).unwrap();
    edit(&mut state, &workspace, json!([{"old":"b","new":"B"}])).unwrap();
    assert_eq!(
        fs::read_to_string(dir.path().join("file")).unwrap(),
        "a\nB\nC\n"
    );
    let err = edit(
        &mut state,
        &workspace,
        json!([{"old":"a\nb\nc","new":"danger"}]),
    )
    .unwrap_err();
    assert_eq!(err["code"], "invalid_replacement");
    assert_eq!(err["reason"], "match_not_found");
    assert_eq!(
        edit(
            &mut state,
            &workspace,
            json!([{"old":"a","new":"A"},{"old":"c"}])
        )
        .unwrap_err()["field"],
        "changes[1].new"
    );
    assert_eq!(
        fs::read_to_string(dir.path().join("file")).unwrap(),
        "a\nB\nC\n"
    );
}

#[test]
fn edits_apply_to_the_live_file_and_keep_external_changes() {
    let (dir, workspace, mut state) = fixture("a\nb");
    read(&mut state, &workspace, json!({"path":"file"}));
    fs::write(dir.path().join("file"), "a\nnew\nb").unwrap();
    edit(&mut state, &workspace, json!([{"old":"b","new":"B"}])).unwrap();
    assert_eq!(
        fs::read_to_string(dir.path().join("file")).unwrap(),
        "a\nnew\nB"
    );
    let missing = state.edit(
        &workspace,
        json!({"path":"absent.rs","changes":[{"old":"x","new":"y"}]}),
        Editing::default(),
    );
    let data = file_error("edit", Some("absent.rs"), missing.err().unwrap().as_ref()).unwrap();
    assert_eq!(data["code"], "not_found");
    assert_eq!(data["suggestions"], json!(["file"]));
}

#[test]
fn ambiguous_matches_report_their_lines_and_at_line_selects_one() {
    let (dir, workspace, mut state) = fixture("key visible\nkey hidden\n");
    let err = edit(&mut state, &workspace, json!([{"old":"key","new":"K"}])).unwrap_err();
    assert_eq!(err["reason"], "ambiguous_match");
    assert_eq!(err["lines"], json!([1, 2]));
    assert_eq!(
        err["context"],
        json!([{"line":1,"text":"key visible\n"},{"line":2,"text":"key hidden\n"}])
    );
    let err = edit(
        &mut state,
        &workspace,
        json!([{"old":"key","new":"K","at_line":3}]),
    )
    .unwrap_err();
    assert_eq!(err["reason"], "match_not_found");
    assert_eq!(err["nearest"]["line"], 2);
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
    let mut args = json!({"files":[
        {"path":"file","changes":[{"old":"key","new":"A","at_line":1}]},
        {"path":"file","changes":[{"old":"key","new":"B"}]}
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
    let (_, status) = state.apply_patch(&workspace, args).unwrap();
    assert_eq!(
        status["argument_adjustments"],
        json!(["Combined repeated paths before validation."])
    );
    assert_eq!(status["written"], json!(["file"]));
    assert_eq!(
        fs::read_to_string(dir.path().join("file")).unwrap(),
        "A\nB\nkey key\n"
    );
}

#[test]
fn hashline_edits_use_labels_from_the_latest_read() {
    let (dir, workspace, mut state) = fixture("one\ntwo\nthree\n");
    let page = state
        .read(
            &workspace,
            json!({"path":"file"}),
            true,
            EditFormat::Hashline,
        )
        .unwrap();
    let lines = page["lines"].as_array().unwrap();
    assert!(lines[0]["label"].as_str().unwrap().contains('#'));
    let editing = Editing {
        format: EditFormat::Hashline,
    };
    let change = json!([{"first":lines[1]["label"],"last":lines[1]["label"],"new":"deux\n"}]);
    let mutation = state
        .edit(&workspace, json!({"path":"file","changes":change}), editing)
        .unwrap();
    assert_eq!(mutation.into_output()["status"], "edited");
    assert_eq!(
        fs::read_to_string(dir.path().join("file")).unwrap(),
        "one\ndeux\nthree\n"
    );
    fs::write(dir.path().join("file"), "one\ndeux\nthree\nfour\n").unwrap();
    let stale = state
        .edit(&workspace, json!({"path":"file","changes":change}), editing)
        .err()
        .unwrap();
    let data = file_error("edit", Some("file"), stale.as_ref()).unwrap();
    assert_eq!(data["code"], "invalid_input");
    assert!(data["error"].as_str().unwrap().contains("label"));
}

#[test]
fn a_labeled_edit_returns_labels_for_the_next_edit() {
    let text: String = (1..=30).map(|n| format!("line {n}\n")).collect();
    let (dir, workspace, mut state) = fixture(&text);
    let editing = Editing {
        format: EditFormat::Hashline,
    };
    let page = state
        .read(&workspace, json!({"path":"file"}), true, editing.format)
        .unwrap();
    let label = |rows: &Value, prefix: &str| {
        rows.as_array()
            .unwrap()
            .iter()
            .map(|row| row["label"].clone())
            .find(|label| label.as_str().unwrap().starts_with(prefix))
            .unwrap()
    };
    let (third, fifth) = (label(&page["lines"], "3#"), label(&page["lines"], "5#"));
    let mut edit = |changes: Value| {
        state
            .edit(
                &workspace,
                json!({"path":"file","changes":changes}),
                editing,
            )
            .unwrap()
            .into_output()
    };
    let first = edit(json!([{"first":third,"last":fifth,"new":"three to five\n"}]));
    let texts: Vec<_> = first["lines"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["text"].as_str().unwrap())
        .collect();
    assert_eq!(
        texts,
        [
            "line 1\n",
            "line 2\n",
            "three to five\n",
            "line 6\n",
            "line 7\n"
        ]
    );
    // No read in between: the labels belong to the published version.
    let sixth = label(&first["lines"], "4#");
    edit(json!([{"first":sixth,"last":sixth,"new":"six\n"}]));
    let result = fs::read_to_string(dir.path().join("file")).unwrap();
    assert!(result.starts_with("line 1\nline 2\nthree to five\nsix\nline 7\n"));

    let large = edit_all(&mut state, &workspace, editing, &"new\n".repeat(500));
    assert_eq!(large["lines"].as_array().unwrap().len(), 60);
}

fn edit_all(state: &mut Files, workspace: &Workspace, editing: Editing, new: &str) -> Value {
    let page = state
        .read(workspace, json!({"path":"file"}), true, editing.format)
        .unwrap();
    let rows = page["lines"].as_array().unwrap();
    let change = json!({"first":rows[0]["label"],"last":rows[rows.len() - 1]["label"],"new":new});
    state
        .edit(
            workspace,
            json!({"path":"file","changes":[change]}),
            editing,
        )
        .unwrap()
        .into_output()
}

#[test]
fn write_creates_parents_and_replaces_only_versions_the_session_knows() {
    let root = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(root.path()).unwrap();
    let mut state = Files::default();
    let path = "a/b/c";
    state
        .write(&workspace, json!({"path":path,"text":"first"}))
        .unwrap();
    // The session wrote every byte, so replacing it needs no read.
    state
        .write(&workspace, json!({"path":path,"text":"second"}))
        .unwrap();
    assert_eq!(std::fs::read(root.path().join(path)).unwrap(), b"second");
    for (args, code) in [
        (
            json!({"path":"denied/.agentor/local/file","text":"x"}),
            "permission_denied",
        ),
        (
            json!({"path":"a/b/c/sub/file","text":"x"}),
            "not_a_directory",
        ),
    ] {
        let error = state.write(&workspace, args.clone()).err().unwrap();
        let data = file_error("write", args["path"].as_str(), error.as_ref()).unwrap();
        assert!(data.get("next_call").is_none());
        assert_eq!(data["code"], code);
    }
    assert!(!root.path().join("denied").exists());

    let (dir, workspace, mut state) = fixture("before\n");
    let overwrite = json!({"path":"file","text":"overwrite\n"});
    let error = state.write(&workspace, overwrite.clone()).err().unwrap();
    let data = file_error("write", Some("file"), error.as_ref()).unwrap();
    assert_eq!(data["code"], "unread");
    assert_eq!(
        data["next_call"],
        json!({"name":"read", "arguments":{"path":"file"}})
    );
    // A read in a session that cannot edit does not make the version known.
    state
        .read(
            &workspace,
            data["next_call"]["arguments"].clone(),
            false,
            EditFormat::Exact,
        )
        .unwrap();
    let error = state.write(&workspace, overwrite.clone()).err().unwrap();
    assert_eq!(
        file_error("write", Some("file"), error.as_ref()).unwrap()["code"],
        "unread"
    );
    let _ = read(
        &mut state,
        &workspace,
        data["next_call"]["arguments"].clone(),
    );
    fs::write(dir.path().join("file"), "changed elsewhere\n").unwrap();
    let error = state.write(&workspace, overwrite.clone()).err().unwrap();
    let data = file_error("write", Some("file"), error.as_ref()).unwrap();
    assert_eq!(data["code"], "stale_read");
    assert_eq!(data["next_call"]["name"], "read");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("file")).unwrap(),
        "changed elsewhere\n"
    );
    let _ = read(&mut state, &workspace, json!({"path":"file","end_line":1}));
    state.write(&workspace, overwrite).unwrap();
    assert_eq!(
        std::fs::read_to_string(dir.path().join("file")).unwrap(),
        "overwrite\n"
    );
}

#[test]
fn move_and_delete_require_the_known_version_and_carry_it_over() {
    let (dir, workspace, mut state) = fixture("content\n");
    let error = state
        .move_file(&workspace, json!({"path":"file","destination":"moved"}))
        .err()
        .unwrap();
    assert_eq!(
        file_error("move", Some("file"), error.as_ref()).unwrap()["code"],
        "unread"
    );
    let error = state
        .delete(&workspace, json!({"path":"file"}))
        .err()
        .unwrap();
    assert_eq!(
        file_error("delete", Some("file"), error.as_ref()).unwrap()["code"],
        "unread"
    );
    let _ = read(&mut state, &workspace, json!({"path":"file"}));
    state
        .move_file(&workspace, json!({"path":"file","destination":"moved"}))
        .unwrap();
    assert!(!dir.path().join("file").exists());
    // The moved bytes are still known, so they can be replaced without a read.
    state
        .write(&workspace, json!({"path":"moved","text":"replaced\n"}))
        .unwrap();
    assert_eq!(
        fs::read_to_string(dir.path().join("moved")).unwrap(),
        "replaced\n"
    );
    fs::write(dir.path().join("moved"), "external\n").unwrap();
    let error = state
        .delete(&workspace, json!({"path":"moved"}))
        .err()
        .unwrap();
    assert_eq!(
        file_error("delete", Some("moved"), error.as_ref()).unwrap()["code"],
        "stale_read"
    );
    let _ = read(&mut state, &workspace, json!({"path":"moved"}));
    let mutation = state.delete(&workspace, json!({"path":"moved"})).unwrap();
    assert_eq!(mutation.into_output()["status"], "deleted");
    assert!(!dir.path().join("moved").exists());
}

#[test]
fn stale_edits_point_back_to_read_without_edit_options() {
    let error: Box<dyn Error> = MutationError::StaleRead.into();
    let data = file_error("edit", Some("src/lib.rs"), error.as_ref()).unwrap();
    assert_eq!(data["code"], "stale_read");
    assert_eq!(
        data["next_call"],
        json!({"name":"read", "arguments":{"path":"src/lib.rs"}})
    );
}

#[tokio::test]
async fn a_wildcard_read_names_the_real_file_and_its_next_page() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("dep-1a")).unwrap();
    std::fs::write(
        dir.path().join("dep-1a/lib.rs"),
        "line\n".repeat(VIEW_LINES + 1),
    )
    .unwrap();
    let workspace = Workspace::new(dir.path())
        .unwrap()
        .for_file_tools()
        .with_path_wildcards();
    let real = Path::new("dep-1a").join("lib.rs");
    let real = real.to_str().unwrap();
    let mut state = Files::default();
    let page = read(&mut state, &workspace, json!({"path":"dep-*/lib.rs"}));
    assert_eq!(page["path"], real);
    assert_eq!(page["next_args"]["path"], real);
    assert_eq!(page["next_args"]["start_line"], VIEW_LINES + 1);

    let batch = read_batch(
        &workspace,
        json!({"paths":["dep-*/lib.rs", "none-*/lib.rs"]}),
    )
    .await
    .unwrap();
    assert_eq!(batch["failed"], 1);
    assert_eq!(batch["results"][0]["path"], real);
    assert_eq!(batch["results"][1]["path"], "none-*/lib.rs");
}
