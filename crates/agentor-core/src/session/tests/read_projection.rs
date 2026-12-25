use serde_json::json;

use super::*;

#[tokio::test]
async fn overlapping_read_batch_covers_earlier_rows_without_hiding_changes_or_snapshots() {
    let ranges = [(1, 6), (1, 6), (2, 3), (4, 5)];
    let ids = ["original", "snapshot", "batch", "latest"];
    let names = ["read", "read", "read_batch", "read"];
    let path = "one.rs";
    let lines = |start, end, changed| {
        (start..=end)
            .map(|number| {
                let text = if changed && number == 4 { "new" } else { "old" };
                json!({"number":number,"text":text.repeat(30),"truncated":false})
            })
            .collect::<Vec<_>>()
    };
    let output = [
        json!({"lines":lines(1,6,false),"next_line":7}),
        json!({"path":path,"snapshot_id":"latest-snapshot","text":"exact text","next_line":7}),
        json!({"results":[{"path":path,"result":{"lines":lines(2,3,false),"next_line":4}}, {"path":"missing","error":"missing file".repeat(30)}]}),
        json!({"lines":lines(4,5,true),"next_line":6}),
    ];
    let provider = Provider::new(
        ids.iter()
            .zip(names)
            .zip(ranges)
            .map(|((&id, name), (start_line, end_line))| {
                let mut response = tool_response(&[(id, name)]);
                let call = &mut response.message.tool_calls[0];
                call.arguments = json!({"path":path,"start_line":start_line,"end_line":end_line})
                    .as_object()
                    .unwrap()
                    .clone();
                if id == "snapshot" {
                    call.arguments.insert("for_edit".into(), json!(true));
                }
                if name == "read_batch" {
                    call.arguments.remove("path");
                    call.arguments
                        .insert("paths".into(), json!([path, "missing"]));
                }
                response
            })
            .chain([done_response()]),
    );
    // Small enough for the reads to exceed two thirds of the input budget.
    let mut session = Session::new("fixture".into(), String::new(), vec![])
        .with_model_limits(NonZeroU32::new(1100), NonZeroU32::new(128));
    session.start_turn("inspect the file".into()).unwrap();
    for (id, value) in ids.into_iter().zip(&output) {
        session
            .step(&provider, CancellationToken::new(), |_| Ok(()))
            .await
            .unwrap();
        session
            .submit_result(ToolResult {
                images: vec![],
                tool_call_id: id.into(),
                content: value.to_string(),
            })
            .unwrap();
    }
    session
        .step(&provider, CancellationToken::new(), |_| Ok(()))
        .await
        .unwrap();
    let requests = provider.requests.lock().unwrap();
    let messages = &requests.last().unwrap().messages;
    for (i, id) in ids.into_iter().enumerate() {
        assert!(matches!(&messages[2*i+1], Message::Assistant(a) if a.tool_calls[0].id == id));
        let Message::Tool(result) = &messages[2 * i + 2] else {
            panic!("missing tool result")
        };
        assert_eq!(result.tool_call_id, id);
        let expected = match i {
            0 => format!(
                "read \"one.rs\"\nlines_in_other_reads: 3\nnext_line: 7\n1 | {old}\n4 | {old}\n6 | {old}\n",
                old = "old".repeat(30)
            ),
            3 => format!(
                "read \"one.rs\"\nnext_line: 6\n4 | {}\n5 | {}\n",
                "new".repeat(30),
                "old".repeat(30)
            ),
            2 => {
                assert!(result.content.contains("read_batch\n"));
                assert!(result.content.contains("next_line: 4"));
                assert!(result.content.contains("2 | old"));
                assert!(result.content.contains("error: \"missing file"));
                assert!(result.content.len() < output[i].to_string().len());
                result.content.clone()
            }
            _ => output[i].to_string(),
        };
        assert_eq!(result.content, expected);
        let original_payload = output[i].to_string();
        assert!(
            matches!(&session.history().unwrap()[2*i+2], Message::Tool(original) if original.content == original_payload)
        );
    }
}

#[tokio::test]
async fn confirmed_edit_names_the_outdated_read_until_the_file_is_read_again() {
    let old = json!({"lines":[{"number":1,"text":"same text","truncated":false}]});
    let steps = [
        ("old", "read", "./notes.txt", old.clone()),
        ("other", "read", "other.txt", old.clone()),
        (
            "edited",
            "edit",
            "notes.txt",
            json!({"path":"notes.txt","status":"edited"}),
        ),
        ("new", "read", "notes.txt", old.clone()),
        (
            "failed",
            "edit",
            "notes.txt",
            json!({"error":"not written"}),
        ),
    ];
    for window in [None, NonZeroU32::new(8192)] {
        let provider = Provider::new(
            steps
                .iter()
                .map(|(id, name, path, _)| {
                    let mut response = tool_response(&[(id, name)]);
                    response.message.tool_calls[0]
                        .arguments
                        .insert("path".into(), json!(path));
                    response
                })
                .chain([done_response()]),
        );
        let mut session = Session::new("fixture".into(), String::new(), vec![])
            .with_model_limits(window, NonZeroU32::new(128));
        session.start_turn("edit and re-read".into()).unwrap();
        for (id, _, _, value) in &steps {
            session
                .step(&provider, CancellationToken::new(), |_| Ok(()))
                .await
                .unwrap();
            session
                .submit_result(ToolResult {
                    tool_call_id: (*id).into(),
                    content: value.to_string(),
                    images: vec![],
                })
                .unwrap();
        }
        session
            .step(&provider, CancellationToken::new(), |_| Ok(()))
            .await
            .unwrap();
        let requests = provider.requests.lock().unwrap();
        let outdated = |request: &ModelRequest| {
            matches!(request.messages.last(), Some(Message::Tool(result))
                if result.content.contains("Files changed after you last read them: [\"notes.txt\"]"))
        };
        assert_eq!(
            requests.iter().map(outdated).collect::<Vec<_>>(),
            [false, false, false, true, false, false]
        );
        let shown = &requests.last().unwrap().messages;
        let history = session.history().unwrap();
        for (i, (id, _, _, value)) in steps.iter().enumerate() {
            assert!(matches!(&shown[2*i+1], Message::Assistant(a) if a.tool_calls[0].id == *id));
            let Message::Tool(result) = &shown[2 * i + 2] else {
                panic!("missing tool result")
            };
            assert_eq!(result.tool_call_id, *id);
            // The history itself is not rewritten: the status names outdated files.
            assert!(!result.content.starts_with("Historical read"));
            let original_payload = value.to_string();
            assert!(
                matches!(&history[2*i+2], Message::Tool(original) if original.content == original_payload)
            );
        }
    }
}

#[tokio::test]
async fn compact_tool_results_reduce_request_size_without_changing_history() {
    let label = "9#0123456789abcdef0123456789abcdef";
    let stdout = format!(
        "launch\n{}\nOMITTED-MIDDLE\n{}\ndone\n",
        "ж".repeat(10_000),
        "ж".repeat(10_000)
    );
    let raw = [
        json!({"path":"src/file.rs","snapshot_id":"snapshot","next_line":9,"next_byte":40,
            "lines":[{"label":label,"text":"partial","truncated":true}]}),
        json!({"truncated":true,"next_offset":11,"lines":[
            {"path":"src/fixture/file.rs","number":9,"text":"  hit", "matched":true,"truncated":true,"byte_offset":12},
            {"path":"src/fixture/file.rs","number":10,"text":"  context", "matched":false}]}),
        json!({"status":"timed_out","exit_code":null,"success":false,"timeout_reason":"wall_clock",
            "stdout":{"text":stdout,"truncated":false,"reached_eof":true},
            "stderr":{"text":"fatal: timed out\n","truncated":true,"reached_eof":false},
            "diagnostics":{"attempt_id":42,"stdout":{"bytes":stdout.len()}}}),
    ];
    let calls = [("r", "read"), ("g", "grep"), ("c", "exec")];
    for window in [None, NonZeroU32::new(32768)] {
        let provider = Provider::new([tool_response(&calls), done_response()]);
        let mut session = Session::new("fixture".into(), String::new(), vec![])
            .with_model_limits(window, NonZeroU32::new(128));
        session.start_turn("inspect and verify".into()).unwrap();
        session
            .step(&provider, CancellationToken::new(), |_| Ok(()))
            .await
            .unwrap();
        for ((id, _), value) in calls.iter().zip(&raw) {
            session
                .submit_result(ToolResult {
                    tool_call_id: (*id).into(),
                    content: value.to_string(),
                    images: vec![],
                })
                .unwrap();
        }
        session
            .step(&provider, CancellationToken::new(), |_| Ok(()))
            .await
            .unwrap();
        let requests = provider.requests.lock().unwrap();
        let request = requests.last().unwrap();
        let shown: Vec<_> = request
            .messages
            .iter()
            .filter_map(|message| match message {
                Message::Tool(result) => Some(result.content.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(shown.len(), 3);
        assert!(shown[0].contains(&format!("{label} [truncated] | partial")));
        assert!(shown[0].contains("next_byte: 40"));
        assert!(shown[0].contains("snapshot_id: \"snapshot\""));
        assert!(shown[1].contains("next_offset: 11"));
        assert!(shown[1].contains("9 [byte_offset=12] [match] [truncated] |   hit"));
        assert!(shown[1].contains("10 [context] |   context"));
        assert_eq!(shown[1].matches("src/fixture/file.rs").count(), 1);
        assert!(shown[2].contains("process_log(attempt_id=42, stream=\"stdout\")"));
        assert!(shown[2].contains("timeout_reason: \"wall_clock\""));
        assert!(shown[2].contains("stderr [truncated] [EOF not reached]"));
        assert!(shown[2].contains("fatal: timed out"));
        assert!(!shown[2].contains("OMITTED-MIDDLE"));
        let mut baseline = request.clone();
        for (result, original) in baseline
            .messages
            .iter_mut()
            .filter_map(|message| match message {
                Message::Tool(result) => Some(result),
                _ => None,
            })
            .zip(&raw)
        {
            result.content = original.to_string();
        }
        let before = serde_json::to_vec(&baseline).unwrap().len();
        let after = serde_json::to_vec(request).unwrap().len();
        eprintln!("window={window:?}: {before} → {after} normalized request bytes");
        assert!(after < before / 2);
        let history = session.history().unwrap();
        for (result, original) in history
            .iter()
            .filter_map(|message| match message {
                Message::Tool(result) => Some(result),
                _ => None,
            })
            .zip(&raw)
        {
            assert_eq!(result.content, original.to_string());
        }
    }
}

async fn projected_observation(
    name: &str,
    arguments: serde_json::Value,
    original: &serde_json::Value,
    window: Option<NonZeroU32>,
) -> String {
    let mut response = tool_response(&[("observation", name)]);
    response.message.tool_calls[0].arguments = arguments.as_object().unwrap().clone();
    let provider = Provider::new([response, done_response()]);
    let mut session = Session::new("fixture".into(), String::new(), vec![])
        .with_model_limits(window, NonZeroU32::new(128));
    session.start_turn("inspect".into()).unwrap();
    session
        .step(&provider, CancellationToken::new(), |_| Ok(()))
        .await
        .unwrap();
    let original = original.to_string();
    session
        .submit_result(ToolResult {
            tool_call_id: "observation".into(),
            content: original.clone(),
            images: vec![],
        })
        .unwrap();
    session
        .step(&provider, CancellationToken::new(), |_| Ok(()))
        .await
        .unwrap();
    assert!(
        matches!(&session.history().unwrap()[2], Message::Tool(tool) if tool.content == original)
    );
    let requests = provider.requests.lock().unwrap();
    let Message::Tool(result) = &requests.last().unwrap().messages[2] else {
        panic!("missing projected tool observation");
    };
    assert_eq!(result.tool_call_id, "observation");
    result.content.clone()
}

#[tokio::test]
async fn pressure_keeps_paging_handles_and_originals_for_audited_readers() {
    let text = "unicode Ж\trow\n".repeat(900);
    let cases = [
        (
            "read_batch",
            json!({"paths":["src/file.rs","absent"]}),
            json!({"next_offset":2,"results":[
                {"path":"src/file.rs","result":{"next_line":9,"next_byte":40,"edit_ready":true,"snapshot_id":"abc","text":text}},
                {"path":"absent","error":"missing"}
            ]}),
            vec![
                ("/next_offset", json!(2)),
                ("/results/0/result/snapshot_id", json!("abc")),
                ("/results/0/result/next_byte", json!(40)),
                ("/results/1/error", json!("missing")),
            ],
        ),
        (
            "glob",
            json!({}),
            json!({"paths":vec!["very/long/path.rs"; 1500], "next_offset":1500}),
            vec![("/next_offset", json!(1500))],
        ),
        (
            "symbols",
            json!({}),
            json!({"symbols":[{"name":text}], "syntax_errors":true,"next_offset":200}),
            vec![
                ("/next_offset", json!(200)),
                ("/syntax_errors", json!(true)),
            ],
        ),
        (
            "project_map",
            json!({}),
            json!({"files":[{"path":"src/file.rs","result":{"symbols":[{"name":text}], "next_offset":200}}], "truncated":true}),
            vec![
                ("/files/0/path", json!("src/file.rs")),
                ("/files/0/result/next_offset", json!(200)),
            ],
        ),
        (
            "agent_diff",
            json!({"id":"worker"}),
            json!({"diff":text,"project_file":"changed","path":"x","revision":"conflict","attempt":9,"next_offset":2000}),
            vec![
                ("/project_file", json!("changed")),
                ("/revision", json!("conflict")),
                ("/attempt", json!(9)),
                ("/next_offset", json!(2000)),
            ],
        ),
        (
            "process_log",
            json!({}),
            json!({"text":text,"attempt_id":42,"stream":"stdout","cursor":4096,"next_cursor":8192,"live":true,"complete":false}),
            vec![
                ("/attempt_id", json!(42)),
                ("/cursor", json!(4096)),
                ("/next_cursor", json!(8192)),
                ("/live", json!(true)),
            ],
        ),
        (
            "agent_reply",
            json!({}),
            json!({"text":text,"attempt_id":43,"next_cursor":null}),
            vec![("/attempt_id", json!(43)), ("/next_cursor", json!(null))],
        ),
        (
            "mcp_result",
            json!({"id":"mcp-archive","offset":512}),
            json!({"text":text,"next_offset":949}),
            vec![("/id", json!("mcp-archive")), ("/next_offset", json!(949))],
        ),
        (
            "mcp_call",
            json!({}),
            json!({"preview":text,"mcp_result":"mcp-archive","bytes":9999,"read":"Use mcp_result.","next_offset":512}),
            vec![
                ("/mcp_result", json!("mcp-archive")),
                ("/next_offset", json!(512)),
            ],
        ),
        (
            "web_fetch",
            json!({}),
            json!({"lines":[{"line":1,"text":text}],"url":"https://example.org/","next_offset":5,"next_start_byte":512}),
            vec![
                ("/next_offset", json!(5)),
                ("/next_start_byte", json!(512)),
                ("/url", json!("https://example.org/")),
            ],
        ),
        (
            "git_diff",
            json!({"paths":["x"]}),
            json!({"text":text,"next_offset":4096}),
            vec![("/next_offset", json!(4096))],
        ),
        (
            "diagnostics",
            json!({}),
            json!({"result":[{"message":text}],"status":"ready"}),
            vec![("/status", json!("ready"))],
        ),
        (
            "rename_symbol",
            json!({}),
            json!({"result":{"changes":{"file:///x":[{"range":{"start":1,"end":2},"newText":text}]}}}),
            vec![("/result/changes/file:~1~1~1x/0/range/start", json!(1))],
        ),
        (
            "skill_read",
            json!({}),
            json!({"id":"fixture","path":"resource","text":text,"provenance":{"source":"project"}}),
            vec![
                ("/id", json!("fixture")),
                ("/path", json!("resource")),
                ("/provenance/source", json!("project")),
            ],
        ),
        (
            "artifact_read",
            json!({}),
            json!({"id":"artifact","text":text,"next_offset":4096}),
            vec![("/id", json!("artifact")), ("/next_offset", json!(4096))],
        ),
        (
            "team_board",
            json!({}),
            json!({"next_offset":3,"current_goal":{"id":7,"revision":2},"items":[
                {"id":"item","status":"submitted","expected_result":text,"artifacts":["evidence"],"dependencies":["setup"],"stale":false}
            ]}),
            vec![
                ("/items/0/artifacts/0", json!("evidence")),
                ("/items/0/dependencies/0", json!("setup")),
                ("/items/0/status", json!("submitted")),
                ("/current_goal/revision", json!(2)),
                ("/next_offset", json!(3)),
            ],
        ),
    ];
    for (name, args, value, metadata) in cases {
        let result = projected_observation(name, args, &value, NonZeroU32::new(4096)).await;
        let shortened: serde_json::Value = serde_json::from_str(&result).unwrap();
        assert_eq!(shortened["output_omitted"], true, "{name}");
        if name == "read_batch" {
            let note = shortened["projection_note"].as_str().unwrap();
            assert!(note.contains("repeated unchanged reads may pause"));
            assert!(!note.contains("Repeat this read"));
        }
        for (path, expected) in metadata {
            assert_eq!(shortened.pointer(path), Some(&expected), "{name}: {path}");
        }
        if name == "agent_reply" {
            assert!(result.contains("with agent_reply"));
        }
        if name == "process_log" {
            assert!(result.contains("with process_log"));
        }
        if name.starts_with("mcp_") {
            assert!(result.contains("do not repeat the originating MCP call"));
        }
        assert!(result.len() < value.to_string().len() / 2, "{name}");
    }
}

#[tokio::test]
async fn stateful_and_unrecognized_results_are_not_discarded() {
    let text = "opaque state ".repeat(95);
    for (name, value) in [
        (
            "team_receive",
            json!({"messages":[{"body":text}],"remaining":4}),
        ),
        ("write", json!({"path":"x","text":text,"status":"written"})),
        (
            "mcp_call",
            json!({"result":{"text":text},"status":"completed"}),
        ),
        (
            "process_wait",
            json!({"status":"wait_yielded","notice":{"event":"guidance","text":text}}),
        ),
        ("process_log", json!({"error":text})),
        ("read", json!({"next_line":null,"unknown":text})),
    ] {
        let result = projected_observation(name, json!({}), &value, NonZeroU32::new(2048)).await;
        assert!(!result.contains("output_omitted"), "{name}");
        assert!(result.contains(&text), "{name}");
    }
}

#[tokio::test]
async fn labeled_lines_are_shown_without_json_escapes() {
    let value = json!({"status":"edited","path":"a.rs","lines":[
        {"label":"1#a1b2c3","text":"let s = \"x\";\n"},
        {"label":"2#d4e5f6","text":"windows\r\n"},
        {"label":"3#0a1b2c","text":"cut","truncated":true},
        {"label":"4#3d4e5f","text":"last"},
    ]});
    let shown = projected_observation("edit", json!({"path":"a.rs"}), &value, None).await;
    assert_eq!(
        shown,
        concat!(
            "edit \"a.rs\"\nstatus: \"edited\"\n",
            "1#a1b2c3 | let s = \"x\";\n",
            "2#d4e5f6 [CRLF] | windows\n",
            "3#0a1b2c [truncated] | cut\n",
            "4#3d4e5f [no EOL] | last\n",
        )
    );
    let plain = json!({"status":"edited","path":"a.rs"});
    let shown = projected_observation("edit", json!({"path":"a.rs"}), &plain, None).await;
    assert_eq!(shown, plain.to_string());
}

#[tokio::test]
async fn a_search_without_matches_says_so() {
    let value = json!({"lines":[],"truncated":false});
    let shown = projected_observation("grep", json!({"pattern":"x"}), &value, None).await;
    assert_eq!(shown, "grep\nno matches\n");
    let next = json!({"pattern":"x","offset":60});
    let shown = projected_observation("grep", next, &value, None).await;
    assert_eq!(shown, "grep\nno more matches\n");
}

#[tokio::test]
async fn a_directory_is_listed_one_name_per_line() {
    let value = json!({"entries":[
        {"name":"src","kind":"directory"},
        {"name":"main.rs","kind":"file"},
        {"name":"current","kind":"link"},
        {"name":"fake [link]","kind":"file"},
        {"name":"two\nlines","kind":"file"},
    ],"next_after":"two\nlines","next_args":{"path":".","after":"two\nlines"}});
    let shown = projected_observation("read", json!({"path":"."}), &value, None).await;
    assert_eq!(
        shown,
        concat!(
            "read \".\"\n",
            "next_after: \"two\\nlines\"\n",
            "next_args: {\"after\":\"two\\nlines\",\"path\":\".\"}\n",
            "entries (5):\nsrc/\nmain.rs\ncurrent [link]\n\"fake [link]\"\n\"two\\nlines\"\n",
        )
    );
}

#[tokio::test]
async fn a_failed_command_shows_most_of_its_output_from_the_end() {
    let log: String = (0..4000).map(|n| format!("line {n}\n")).collect();
    let shown = |success: bool| {
        let value = json!({"status":"exited","exit_code":i32::from(!success),"success":success,
            "stdout":{"text":log,"truncated":false,"reached_eof":true},
            "stderr":{"text":"","truncated":false,"reached_eof":true},
            "diagnostics":{"attempt_id":7,"stdout":{"bytes":log.len()}}});
        async move { projected_observation("shell", json!({}), &value, None).await }
    };
    let (failed, passed) = (shown(false).await, shown(true).await);
    assert!(
        (14 * 1024..18 * 1024).contains(&failed.len()),
        "{}",
        failed.len()
    );
    assert!(
        (7 * 1024..10 * 1024).contains(&passed.len()),
        "{}",
        passed.len()
    );
    let (head, tail) = failed.split_once("[output omitted").unwrap();
    assert!(head.contains("line 0\n") && tail.contains("line 3999\n"));
    assert!(tail.len() > 2 * head.len());
}

#[tokio::test]
async fn goal_actions_do_not_repeat_the_goal_that_accompanies_every_request() {
    let value = json!({
        "goal":{"id":3,"revision":2,"status":"active",
            "spec":{"outcome":"Ship","constraints":["Build"]},
            "assignment":{"request":"long request ".repeat(500),"acceptance":{"outcome":"Ship","constraints":[]}},
            "progress":[{"criterion_id":1,"status":"verified","evidence":"built"}],
            "verification":{"passed":true,"evidence":"all checks","coverage":["done"],"check_ids":[7]}},
        "allowed_actions":["get","complete"],
        "verification_readiness":{"ready_to_complete":false,"blocker":"unread report",
            "coverage_order":"Original outcome first","complete_requires":"Passing verification"},
        "next_step":"Read the report."
    });
    let shown =
        projected_observation("session_goal", json!({"action":"verify"}), &value, None).await;
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&shown).unwrap(),
        json!({
            "goal":{"id":3,"revision":2,"status":"active","verification":{"passed":true,"check_ids":[7]}},
            "allowed_actions":["get","complete"],
            "verification_readiness":{"ready_to_complete":false,"blocker":"unread report"},
            "next_step":"Read the report."
        })
    );
    let whole = projected_observation("session_goal", json!({"action":"get"}), &value, None).await;
    assert_eq!(whole, value.to_string());
}

#[tokio::test]
async fn a_command_result_states_its_outcome_in_one_line() {
    let stream = |text: &str| json!({"text":text,"truncated":false,"reached_eof":true});
    let mut value = json!({"id":3,"status":"exited","exit_code":0,"success":true,"elapsed_ms":1249,
        "stdout":stream("ok\n"),"stderr":stream(""),"attempt_id":17,
        "diagnostics":{"attempt_id":17,"stdout":{"bytes":3,"complete":true},
            "stderr":{"bytes":0,"complete":true}}});
    let shown = |value: serde_json::Value| async move {
        projected_observation("process_wait", json!({}), &value, None).await
    };
    assert_eq!(
        shown(value.clone()).await,
        "exit 0 (1.2s) attempt 17\nid: 3\nstdout:\nok\nstderr: (empty)\n"
    );

    // What the line does not say stays visible.
    value["status"] = json!("timed_out");
    value["exit_code"] = json!(null);
    value["elapsed_ms"] = json!(950);
    value["hint"] = json!("check stderr");
    value["diagnostics"]["stdout"] = json!({"bytes":900,"complete":false});
    value["diagnostics"]["stderr"] = json!({"error":"disk full"});
    assert_eq!(
        shown(value.clone()).await,
        concat!(
            "timed_out (950ms) attempt 17\nhint: \"check stderr\"\nid: 3\nsuccess: true\n",
            "stdout [saved incompletely] [900 bytes saved]:\nok\n",
            "stderr [not saved: \"disk full\"]: (empty)\n",
        )
    );
}

#[test]
fn a_worker_reply_is_shown_once_per_attempt_and_turn() {
    use agentor_model::{AssistantMessage, ToolCall};

    let project_results = |messages: &[Message]| {
        let request = agentor_model::ModelRequest {
            cache_key: None,
            model: "fixture".into(),
            instructions: None,
            tools: vec![],
            messages: messages.to_vec(),
            images: Default::default(),
            generation: Default::default(),
        };
        let (request, _) =
            crate::session::context::build_request(&request, None, None, None, &[]).unwrap();
        request.messages
    };

    let reply = "Found it.\nreply: null\n".repeat(20);
    let status = |attempt: u64, reply: &str| {
        json!({"id":"reader","phase":"idle","question":null,"goal":[1,2],"stale":false,
            "attempt":{"id":attempt,"kind":"agent_turn","executor":"reader","status":"completed",
                "command_id":null},
            "reply":reply,"historical_reply":null,"work":null})
        .to_string()
    };
    let user = || Message::User {
        content: "continue".into(),
    };
    let mut messages = vec![user()];
    let add = |messages: &mut Vec<Message>, name: &str, content: String| {
        let id = format!("call{}", messages.len());
        messages.push(Message::Assistant(AssistantMessage {
            content: None,
            tool_calls: vec![ToolCall {
                id: id.clone(),
                name: name.into(),
                arguments: Default::default(),
            }],
            continuation: None,
        }));
        messages.push(Message::Tool(ToolResult {
            tool_call_id: id,
            content,
            images: vec![],
        }));
    };
    add(&mut messages, "agent_wait", status(1, &reply));
    add(&mut messages, "agent_status", status(1, &reply));
    add(&mut messages, "agent_status", status(2, &reply));
    messages.push(user());
    add(&mut messages, "agent_status", status(2, &reply));

    let shown: Vec<_> = project_results(&messages)
        .iter()
        .filter_map(|message| match message {
            Message::Tool(result) => Some(result.content.clone()),
            _ => None,
        })
        .collect();
    let heading = "phase: \"idle\"\n";
    let full = |name: &str, attempt: u64| {
        format!(
            "{name} \"reader\"\nattempt: {{\"id\":{attempt},\"status\":\"completed\"}}\n{heading}reply ({} UTF-8 bytes):\n{reply}\n",
            reply.len()
        )
    };
    assert_eq!(shown[0], full("agent_wait", 1));
    assert_eq!(
        shown[1],
        format!(
            "agent_status \"reader\"\nattempt: {{\"id\":1,\"status\":\"completed\"}}\n{heading}reply: unchanged; shown in full earlier in this turn\n"
        )
    );
    // A new attempt and a new turn show the reply again: a turn can be dropped alone.
    assert_eq!(shown[2], full("agent_status", 2));
    assert_eq!(shown[3], full("agent_status", 2));

    // A cut reply says how to read the rest, also when it is not repeated.
    let mut cut: serde_json::Value = serde_json::from_str(&status(3, &reply)).unwrap();
    cut["reply_diagnostics"] = json!({"attempt_id":3,"bytes":9000,"next_cursor":reply.len()});
    let mut messages = vec![user()];
    add(&mut messages, "agent_wait", cut.to_string());
    add(&mut messages, "agent_status", cut.to_string());
    for message in project_results(&messages) {
        if let Message::Tool(result) = message {
            assert!(result.content.ends_with(&format!(
                "\n[reply cut; 9000 bytes in all, read on with agent_reply(attempt_id=3, cursor={})]\n",
                reply.len()
            )));
        }
    }

    // An event without a worker status keeps its form.
    let yielded = json!({"status":"wait_yielded","notice":{"event":"progress"}}).to_string();
    let mut messages = vec![user()];
    add(&mut messages, "agent_wait", yielded.clone());
    assert!(matches!(&project_results(&messages)[2], Message::Tool(t) if t.content == yielded));
}

#[tokio::test]
async fn a_page_too_large_for_the_window_shows_its_beginning_and_continues_there() {
    let lines: Vec<_> = (1..=1000)
        .map(|n| json!({"number":n,"text":"    let value = compute(a, b);","truncated":false}))
        .collect();
    let value = json!({"lines":lines,"next_line":1001,"total_lines":2000,
        "next_args":{"path":"a.rs","start_line":1001,"end_line":1500}});
    let args = json!({"path":"a.rs","end_line":1500});
    for (window, shown) in [(4096, 128), (8192, 256), (65_536, 1000)] {
        let page =
            projected_observation("read", args.clone(), &value, NonZeroU32::new(window)).await;
        let next = format!(
            "next_args: {{\"end_line\":1500,\"path\":\"a.rs\",\"start_line\":{}}}\n",
            shown + 1
        );
        assert!(page.contains(&next), "{window}: {}", &page[..200]);
        assert!(page.contains(&format!("\n{shown} | ")), "{window}");
        assert!(!page.contains(&format!("\n{} | ", shown + 1)), "{window}");
    }
}
