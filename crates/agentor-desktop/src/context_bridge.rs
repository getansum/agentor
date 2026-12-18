//! Only this adapter needs the runtime's request diagnostics.
use agentor_desktop_model::context::{Props, Report};
use agentor_runtime::SessionHandle;

pub fn report(session: &SessionHandle) -> Props {
    let source = match session.context_report() {
        Ok(Some(source)) => source,
        Ok(None) => return Props::Pending,
        Err(_) => return Props::Unavailable,
    };
    Props::Ready(Report {
        estimated_input: source.estimated_input_tokens,
        actual_input: source.actual_input_tokens,
        input_budget: source.budget.map(|b| b.available_input_tokens),
        window: source.budget.map(|b| b.window_tokens),
        output_cap: source.max_output_tokens,
        included_turns: source.included_history_turns,
        omitted_turns: source.omitted_history_turns,
        summarized_turns: source.summarized_history_turns,
        session_input: source.usage.input_tokens,
        session_output: source.usage.output_tokens,
    })
}
