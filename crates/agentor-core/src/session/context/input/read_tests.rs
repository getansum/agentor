use agentor_model::{AssistantMessage, ToolCall, ToolResult};
use serde_json::json;

use super::{Message, project};

#[test]
fn counts_repeat_traffic_and_recalculation_work_on_a_long_sliding_window() {
    let mut history = vec![];
    let width = 32;
    let rounds = 1024;
    for start in 1..=rounds {
        let id = format!("read-{start}");
        history.push(Message::Assistant(AssistantMessage {
            content: None,
            tool_calls: vec![ToolCall {
                id: id.clone(),
                name: "read".into(),
                arguments: json!({"path":"src/lib.rs","start_line":start,"end_line":start+width-1})
                    .as_object()
                    .unwrap()
                    .clone(),
            }],
            continuation: None,
        }));
        history.push(Message::Tool(ToolResult {
            images: vec![],
            tool_call_id: id,
            content: json!({"lines":(start..start+width).map(|n| json!({
                "number":n,"text":format!("line {n}: {}", "synthetic text ".repeat(6)),"truncated":false
            })).collect::<Vec<_>>(),"next_line":start+width}).to_string(),
        }));
    }
    for rounds in [rounds / 2, rounds] {
        let started = std::time::Instant::now();
        let projection = project(&history[..rounds * 2], rounds * 2 - 2);
        assert_eq!(projection.examined_lines, rounds * width);
        assert_eq!(projection.omitted_lines, (rounds - 1) * (width - 1));
        assert_eq!(projection.replacements.len(), rounds - 1);
        eprintln!(
            "read projection: {rounds} batches, {} → {} rows, {} saved result bytes, {:?}",
            projection.examined_lines,
            projection.examined_lines - projection.omitted_lines,
            projection.removed_bytes,
            started.elapsed()
        );
    }
}
