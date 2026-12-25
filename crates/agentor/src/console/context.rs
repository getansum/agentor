use std::io::{self, Write};

use agentor_protocol::{Transcript, TranscriptItem};
use agentor_runtime::ContextReport;
use agentor_tui::{TerminalEvent, TerminalRenderer};

pub(super) fn tool_output(
    session: &agentor_runtime::SessionHandle,
    argument: &str,
    output: &mut impl Write,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut words = argument.split_whitespace();
    let mut renderer = TerminalRenderer::new(output);
    let id = words.next();
    let offset = words.next().unwrap_or("0").parse::<usize>();
    match (id, offset, words.next()) {
        (Some(id), Ok(offset), None) => match page(&session.transcript()?, id, offset) {
            Some((text, end, total)) => {
                renderer.render(TerminalEvent::Result(text))?;
                renderer.render(TerminalEvent::Result(&format!(
                    "Bytes {offset}–{end} of {total}"
                )))?;
            }
            None => renderer.render(TerminalEvent::Error(
                "No recorded result or invalid UTF-8 offset.",
            ))?,
        },
        _ => renderer.render(TerminalEvent::Error(
            "Usage: /tool-output <call-id> [byte-offset]",
        ))?,
    }
    Ok(())
}

/// Up to 4 KiB of the latest result of the call `id`, with the end of the page
/// and the size of the whole result.
fn page<'a>(
    transcript: &'a Transcript,
    id: &str,
    offset: usize,
) -> Option<(&'a str, usize, usize)> {
    let text = transcript
        .entries()
        .iter()
        .rev()
        .find_map(|entry| match &entry.item {
            TranscriptItem::Tool(tool) if tool.call_id == id && tool.result.is_some() => {
                Some(tool.output())
            }
            _ => None,
        })?;
    let mut end = offset.saturating_add(4096).min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    Some((text.get(offset..end)?, end, text.len()))
}

pub(super) fn status_label(window: Option<u64>, report: Option<ContextReport>) -> String {
    if let Some(idle) = report.map(|r| r.idle.as_secs()).filter(|s| *s > 0) {
        return if idle >= 60 {
            format!("Provider delayed · no progress for {idle}s")
        } else {
            format!("Waiting for model · {idle}s")
        };
    }
    if let Some((error, delay)) = report.and_then(|r| r.retry) {
        return format!("{error} · retry in {}s", delay.as_secs_f64().ceil());
    }
    let used = report.and_then(|report| {
        report.actual_input_tokens.map(tokens).or_else(|| {
            report
                .estimated_input_tokens
                .map(|count| format!("~{}", tokens(count)))
        })
    });
    match (used, window) {
        (Some(used), Some(window)) => format!("{used}/{}", tokens(window)),
        (Some(used), None) => format!("{used}/?"),
        (None, Some(window)) => format!("—/{}", tokens(window)),
        (None, None) => String::new(),
    }
}

fn tokens(count: u64) -> String {
    if count < 1_000 {
        return count.to_string();
    }
    let tenths = count.saturating_add(50) / 100;
    if tenths.is_multiple_of(10) {
        format!("{}k", tenths / 10)
    } else {
        format!("{}.{}k", tenths / 10, tenths % 10)
    }
}

pub(super) fn team(usage: agentor_runtime::TokenUsage, output: &mut impl Write) -> io::Result<()> {
    if usage == Default::default() {
        return Ok(());
    }
    let percent = match (usage.cached_input_tokens, usage.input_tokens) {
        (Some(cached), Some(total)) if total > 0 => format!(
            "{}.{:02}%",
            u128::from(cached) * 100 / u128::from(total),
            u128::from(cached) * 10000 / u128::from(total) % 100
        ),
        _ => "-".into(),
    };
    let number = |n: Option<u64>| n.map_or_else(|| "-".to_owned(), |n| n.to_string());
    TerminalRenderer::new(output).render(TerminalEvent::Result(&format!(
        "Runtime including workers (reported): {} input, {} cached ({percent}), {} output, cost {}",
        number(usage.input_tokens),
        number(usage.cached_input_tokens),
        number(usage.output_tokens),
        usage.cost_microusd.map_or_else(
            || "-".into(),
            |n| format!("${}.{:06}", n / 1_000_000, n % 1_000_000)
        )
    )))
}

pub(super) fn show(report: Option<&ContextReport>, output: &mut impl Write) -> io::Result<()> {
    let mut renderer = TerminalRenderer::new(output);
    let Some(report) = report else {
        return renderer.render(TerminalEvent::Result(
            "No model request assembled in this run yet.",
        ));
    };
    renderer.render(TerminalEvent::Result(
        "Context for the last assembled model request:",
    ))?;
    renderer.render(TerminalEvent::Result(&format!(
        "Previous turns: {} included, {} omitted",
        report.included_history_turns, report.omitted_history_turns
    )))?;
    if report.summarized_history_turns != 0 {
        renderer.render(TerminalEvent::Result(&format!(
            "Omitted turns covered by the summary: {}",
            report.summarized_history_turns
        )))?;
    }
    if report.automatic_summary_failed {
        renderer.render(TerminalEvent::Result(
            "Automatic summarization did not produce a usable summary.",
        ))?;
    }
    if report.unsummarized_history_turns() > 0 {
        renderer.render(TerminalEvent::Result(&format!(
            "Earlier turns omitted without a summary: {}. Original history is unchanged.",
            report.unsummarized_history_turns()
        )))?;
    }
    if let Some(estimate) = report.estimate {
        renderer.render(TerminalEvent::Result(&format!(
            "Estimated input (JSON bytes): {} required, {} selected history",
            estimate.required_json_bytes, estimate.selected_history_json_bytes
        )))?;
    } else {
        renderer.render(TerminalEvent::Result("Input estimate unavailable."))?;
    }
    if let Some(tokens) = report.estimated_input_tokens {
        renderer.render(TerminalEvent::Result(&format!(
            "Estimated input: {tokens} tokens"
        )))?;
    }
    if let Some(tokens) = report.actual_input_tokens {
        renderer.render(TerminalEvent::Result(&format!(
            "Provider input: {tokens} tokens"
        )))?;
    }
    let usage = report.usage;
    if usage != Default::default() {
        let number = |v: Option<u64>| v.map_or_else(|| "—".to_string(), |v| v.to_string());
        renderer.render(TerminalEvent::Result(&format!(
            "Reported since opening this session: {} input, {} cached, {} output, cost {}",
            number(usage.input_tokens),
            number(usage.cached_input_tokens),
            number(usage.output_tokens),
            usage.cost_microusd.map_or_else(
                || "—".into(),
                |n| format!("${}.{:06}", n / 1_000_000, n % 1_000_000)
            )
        )))?;
    }
    if let Some(budget) = report.budget {
        renderer.render(TerminalEvent::Result(&format!(
            "Window: {} tokens; input budget: {} (reserves: {} response, {} protocol)",
            budget.window_tokens,
            budget.available_input_tokens,
            budget.response_reserve_tokens,
            budget.protocol_reserve_tokens
        )))?;
    } else {
        renderer.render(TerminalEvent::Result(
            "Model window unknown; no turns were dropped for budget.",
        ))?;
    }
    if let Some(limit) = report.max_output_tokens {
        renderer.render(TerminalEvent::Result(&format!(
            "Output cap: {limit} tokens"
        )))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn footer_distinguishes_estimated_usage_from_provider_usage() {
        let report = ContextReport {
            breakdown: None,
            idle: std::time::Duration::ZERO,
            retry: None,
            usage: Default::default(),
            estimated_input_tokens: Some(24_500),
            actual_input_tokens: None,
            estimate: None,
            included_history_turns: 0,
            omitted_history_turns: 0,
            summarized_history_turns: 0,
            summarized_messages: 0,
            automatic_summary_failed: false,
            max_output_tokens: None,
            budget: None,
        };
        assert_eq!(status_label(None, None), "");
        assert_eq!(status_label(Some(400_000), None), "—/400k");
        assert_eq!(status_label(Some(400_000), Some(report)), "~24.5k/400k");
        let actual = ContextReport {
            actual_input_tokens: Some(25_000),
            ..report
        };
        assert_eq!(status_label(Some(400_000), Some(actual)), "25k/400k");
    }
}
