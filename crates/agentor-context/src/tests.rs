use agentor_model::{AssistantMessage, Message, ToolCall, ToolResult};

use crate::{
    BudgetError, CompactionError, CompactionPrefix, ContextBudget, HistoryGroup, HistoryGroupError,
    RequiredContext,
};

const REQUIRED: RequiredContext<'_> = RequiredContext {
    instructions: "follow the project rules",
    current_goal: "finish the current task",
    input_tokens: 10,
};

fn budget(window: u64) -> ContextBudget {
    ContextBudget {
        window,
        response_reserve: 4,
        protocol_reserve: 2,
        max_input: None,
    }
}

fn user() -> Message {
    Message::User {
        content: "task update".into(),
    }
}

fn calls(ids: &[&str]) -> Message {
    Message::Assistant(AssistantMessage {
        content: None,
        tool_calls: ids
            .iter()
            .map(|id| ToolCall {
                id: (*id).into(),
                name: "read".into(),
                arguments: Default::default(),
            })
            .collect(),
        continuation: None,
    })
}

fn result(id: &str) -> Message {
    Message::Tool(ToolResult {
        images: vec![],
        tool_call_id: id.into(),
        content: "done".into(),
    })
}

#[test]
fn fits_exactly_and_preserves_order() -> Result<(), Box<dyn std::error::Error>> {
    let first = [user()];
    let last = [calls(&["a", "b"]), result("b"), result("a")];
    let history = [HistoryGroup::new(&first, 2)?, HistoryGroup::new(&last, 8)?];
    let selected = budget(26).select(REQUIRED, &history)?;

    assert_eq!(selected.required.instructions, REQUIRED.instructions);
    assert_eq!(selected.required.current_goal, REQUIRED.current_goal);
    assert_eq!(selected.omitted_prefix_groups, 0);
    assert_eq!(selected.input_tokens, 20);
    assert_eq!(selected.history.len(), 2);
    assert!(selected.history[0].messages() == first);
    assert!(selected.history[1].messages() == last);
    Ok(())
}

#[test]
fn drops_only_a_whole_prefix_and_never_skips_a_newer_group()
-> Result<(), Box<dyn std::error::Error>> {
    let first = [user()];
    let middle = [calls(&["a", "b"]), result("b"), result("a")];
    let last = [user()];
    let history = [
        HistoryGroup::new(&first, 1)?,
        HistoryGroup::new(&middle, 12)?,
        HistoryGroup::new(&last, 4)?,
    ];

    let selected = budget(21).select(REQUIRED, &history)?;
    assert_eq!(selected.omitted_prefix_groups, 2);
    assert_eq!(selected.input_tokens, 14);
    assert_eq!(selected.history.len(), 1);
    assert!(selected.history[0].messages() == last);

    let selected = budget(19).select(REQUIRED, &history)?;
    assert_eq!(selected.omitted_prefix_groups, 3);
    assert_eq!(selected.input_tokens, 10);
    assert!(selected.history.is_empty());
    assert!(history[1].messages() == middle);
    Ok(())
}

#[test]
fn distinguishes_invalid_reserves_from_required_context_overflow() {
    assert_eq!(
        ContextBudget {
            window: u64::MAX,
            response_reserve: u64::MAX,
            protocol_reserve: 1,
            max_input: None,
        }
        .select(REQUIRED, &[])
        .err(),
        Some(BudgetError::ReservesExceedWindow)
    );
    assert_eq!(
        budget(15).select(REQUIRED, &[]).err(),
        Some(BudgetError::RequiredContextTooLarge {
            required: 10,
            available: 9,
        })
    );
    assert!(budget(16).select(REQUIRED, &[]).is_ok());
}

#[test]
fn handles_history_cost_that_would_overflow_if_summed() -> Result<(), Box<dyn std::error::Error>> {
    let messages = [user()];
    let history = [
        HistoryGroup::new(&messages, u64::MAX)?,
        HistoryGroup::new(&messages, 1)?,
    ];
    let selected = budget(u64::MAX).select(REQUIRED, &history)?;
    assert_eq!(selected.omitted_prefix_groups, 1);
    assert_eq!(selected.input_tokens, 11);
    Ok(())
}

#[test]
fn rejects_empty_or_structurally_incomplete_groups() {
    assert_eq!(
        HistoryGroup::new(&[], 0).err(),
        Some(HistoryGroupError::Empty)
    );
    assert_eq!(
        HistoryGroup::new(&[calls(&["a", "b"]), result("a")], 9).err(),
        Some(HistoryGroupError::MissingToolResults { assistant_index: 0 })
    );
    assert_eq!(
        HistoryGroup::new(&[user(), calls(&["a"]), user(), result("a")], 9).err(),
        Some(HistoryGroupError::MissingToolResults { assistant_index: 1 })
    );
    assert_eq!(
        HistoryGroup::new(&[result("a")], 9).err(),
        Some(HistoryGroupError::UnexpectedToolResult { index: 0 })
    );
}

#[test]
fn rejects_duplicate_or_unknown_tool_ids_in_a_batch() {
    assert_eq!(
        HistoryGroup::new(&[calls(&["a", "a"])], 9).err(),
        Some(HistoryGroupError::DuplicateToolCallId { index: 0 })
    );
    for invalid_id in ["a", "unknown"] {
        assert_eq!(
            HistoryGroup::new(&[calls(&["a", "b"]), result("a"), result(invalid_id)], 9).err(),
            Some(HistoryGroupError::UnexpectedToolResult { index: 2 })
        );
    }
}

fn reply(text: &str) -> Message {
    Message::Assistant(AssistantMessage {
        content: Some(text.into()),
        tool_calls: vec![],
        continuation: None,
    })
}

#[test]
fn applies_summary_to_unchanged_prefix_and_keeps_existing_and_appended_tail()
-> Result<(), Box<dyn std::error::Error>> {
    let first = [user(), calls(&["a"]), result("a"), reply("first")];
    let second = [user(), reply("second")];
    let prefix = {
        let first_at_capture = first.clone();
        let history = [
            HistoryGroup::new(&first_at_capture, 10)?,
            HistoryGroup::new(&second, 5)?,
        ];
        CompactionPrefix::capture(&history, 1)?
    };

    assert!(prefix.groups().eq([first.as_slice()]));
    let appended = [user(), reply("third")];
    let current = [
        HistoryGroup::new(&first, 20)?,
        HistoryGroup::new(&second, 5)?,
        HistoryGroup::new(&appended, 6)?,
    ];
    let compacted = prefix.apply("summary of the first turn", &current)?;
    assert_eq!(compacted.summary, "summary of the first turn");
    assert_eq!(compacted.tail.len(), 2);
    assert!(std::ptr::eq(compacted.tail, &current[1..]));
    assert!(current[0].messages() == first);
    Ok(())
}

#[test]
fn rejects_changed_shortened_and_regrouped_prefixes() -> Result<(), Box<dyn std::error::Error>> {
    let first = [user(), reply("first")];
    let second = [user(), calls(&["a"]), result("a"), reply("second")];
    let first_group = HistoryGroup::new(&first, 5)?;
    let history = [first_group, HistoryGroup::new(&second, 10)?];
    let prefix = CompactionPrefix::capture(&history, 2)?;
    assert!(prefix.apply("summary", &history)?.tail.is_empty());
    assert_eq!(
        prefix.apply("summary", &history[..1]).err(),
        Some(CompactionError::TooFewGroups {
            required: 2,
            available: 1,
        })
    );

    let mut changed = second.clone();
    changed[2] = Message::Tool(ToolResult {
        images: vec![],
        tool_call_id: "a".into(),
        content: "different result".into(),
    });
    let current = [first_group, HistoryGroup::new(&changed, 10)?];
    assert_eq!(
        prefix.apply("summary", &current).err(),
        Some(CompactionError::PrefixChanged { index: 1 })
    );

    let combined = [first.as_slice(), second.as_slice()].concat();
    let regrouped = [HistoryGroup::new(&combined, 15)?, first_group];
    assert_eq!(
        prefix.apply("summary", &regrouped).err(),
        Some(CompactionError::PrefixChanged { index: 0 })
    );
    Ok(())
}

#[test]
fn rejects_empty_or_out_of_range_compaction_prefix() {
    assert_eq!(
        CompactionPrefix::capture(&[], 0).err(),
        Some(CompactionError::EmptyPrefix)
    );
    assert_eq!(
        CompactionPrefix::capture(&[], 1).err(),
        Some(CompactionError::TooFewGroups {
            required: 1,
            available: 0,
        })
    );
}

#[test]
fn a_working_limit_below_the_window_bounds_the_input() {
    let limited = |max_input| ContextBudget {
        max_input,
        ..budget(100)
    };
    assert_eq!(limited(None).available_input(), Ok(94));
    assert_eq!(limited(Some(200)).available_input(), Ok(94));
    assert_eq!(limited(Some(20)).available_input(), Ok(20));
    assert_eq!(
        limited(Some(9)).select(REQUIRED, &[]).err(),
        Some(BudgetError::RequiredContextTooLarge {
            required: 10,
            available: 9
        })
    );
}
