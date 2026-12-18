use serde_json::{Value, json};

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
        json!({"results":[{"path":path,"result":{"lines":lines(2,3,false),"next_line":4}}, {"path":"missing","error":"missing file"}]}),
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
    let mut session = Session::new("fixture".into(), String::new(), vec![])
        .with_model_limits(NonZeroU32::new(8192), NonZeroU32::new(128));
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
        let projected: Value = serde_json::from_str(&result.content).unwrap();
        if i == 0 {
            assert_eq!(
                projected["lines"],
                json!([
                    lines(1, 1, false)[0],
                    lines(4, 4, false)[0],
                    lines(6, 6, false)[0]
                ])
            );
            assert_eq!(projected["next_line"], 7);
        } else {
            assert_eq!(projected, output[i]);
        }
        let original_payload = output[i].to_string();
        assert!(
            matches!(&session.history().unwrap()[2*i+2], Message::Tool(original) if original.content == original_payload)
        );
    }
}
