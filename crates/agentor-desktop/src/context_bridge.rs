//! Only this adapter needs the runtime's request diagnostics.
use agentor_desktop_model::context::{Props, Report};
use agentor_runtime::{ContextReport, SessionHandle};
use tokio::sync::watch;

/// Subscribe before reading the idle fallback so a request cannot be missed.
pub fn subscribe(
    session: &SessionHandle,
    props: &mut Props,
) -> watch::Receiver<Option<ContextReport>> {
    let mut updates = session.subscribe_context();
    let (window, last) = session.context_status().unwrap_or_default();
    *props = (*updates.borrow_and_update())
        .or(last)
        .map_or(Props::Pending { window }, report);
    updates
}

pub fn report(source: ContextReport) -> Props {
    Props::Ready(Report {
        estimated_input: source.estimated_input_tokens,
        actual_input: source.actual_input_tokens,
        input_budget: source.budget.map(|b| b.available_input_tokens),
        window: source.budget.map(|b| b.window_tokens),
        parts: {
            use agentor_desktop_model::context::Kind::*;
            source
                .estimate
                .map(|e| {
                    let history = e.selected_history_json_bytes;
                    let optional = e.optional_context_json_bytes;
                    if let Some(p) = source.breakdown {
                        vec![
                            (Instructions, p.system + p.control),
                            (Project, p.project + p.team + p.goal + optional),
                            (Tools, p.descriptions + p.schemas),
                            (Messages, history + p.current),
                            (Results, p.results),
                            (Other, p.other),
                        ]
                    } else {
                        vec![
                            (Messages, history),
                            (Project, optional),
                            (Other, e.required_json_bytes),
                        ]
                    }
                })
                .unwrap_or_default()
        },
    })
}
