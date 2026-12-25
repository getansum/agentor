//! Assign run-local operation IDs, including for explicitly parented parallel tasks.
use crate::recording::active;
use serde_json::{Map, Value, json};
use std::{
    cell::RefCell,
    fmt,
    sync::atomic::{AtomicI64, Ordering},
};
use tracing::{
    Event, Metadata, Subscriber,
    field::{Field, Visit},
    span::{Attributes, Id},
};
use tracing_subscriber::{Layer, layer::Context, registry::LookupSpan};

#[derive(Default)]
pub(crate) struct DiagnosticsLayer(AtomicI64);
#[derive(Copy, Clone, Default)]
struct Operation {
    id: i64,
    parent: i64,
}
thread_local! {static STACK:RefCell<Vec<Operation>>=const{RefCell::new(Vec::new())};}
pub(crate) fn current() -> (i64, i64) {
    let op = STACK.with_borrow(|s| s.last().copied().unwrap_or_default());
    (op.id, op.parent)
}
fn operation<S: Subscriber + for<'a> LookupSpan<'a>>(
    ctx: &Context<'_, S>,
    id: &Id,
) -> Option<Operation> {
    ctx.span(id)?.extensions().get::<Operation>().copied()
}

impl<S: Subscriber + for<'a> LookupSpan<'a>> Layer<S> for DiagnosticsLayer {
    fn enabled(&self, m: &Metadata<'_>, _: Context<'_, S>) -> bool {
        m.target() == "agentor_diagnostics" || (m.is_span() && m.target().starts_with("agentor"))
    }
    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
        let Some(span) = ctx.span(id) else { return };
        let parent = span
            .parent()
            .and_then(|s| s.extensions().get::<Operation>().copied())
            .unwrap_or_default()
            .id;
        let op = Operation {
            id: self.0.fetch_add(1, Ordering::Relaxed) + 1,
            parent,
        };
        span.extensions_mut().insert(op);
        if let Some(recorder) = active() {
            let mut fields = Fields::new(json!({"kind":span.name()}));
            attrs.record(&mut fields);
            let content = fields.content();
            recorder.emit(op.id, parent, "operation_started", fields.metadata, content);
        }
    }
    fn on_enter(&self, id: &Id, ctx: Context<'_, S>) {
        if let Some(op) = operation(&ctx, id) {
            STACK.with_borrow_mut(|s| s.push(op));
        }
    }
    fn on_exit(&self, id: &Id, ctx: Context<'_, S>) {
        if let Some(op) = operation(&ctx, id) {
            STACK.with_borrow_mut(|s| {
                if let Some(i) = s.iter().rposition(|o| o.id == op.id) {
                    s.remove(i);
                }
            });
        }
    }
    fn on_close(&self, id: Id, ctx: Context<'_, S>) {
        if let Some(recorder) = active()
            && let Some(op) = operation(&ctx, &id)
        {
            recorder.emit(op.id, op.parent, "operation_closed", json!({}), None);
        }
    }
    fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
        let Some(recorder) = active() else { return };
        let (id, parent) = current();
        let mut fields = Fields::new(json!({"level":event.metadata().level().as_str()}));
        event.record(&mut fields);
        let content = fields.content();
        recorder.emit(
            id,
            parent,
            event.metadata().name(),
            fields.metadata,
            content,
        );
    }
}

/// The fields of one event. Only known names and categories are metadata, which
/// a report shows as it is. Anything else may be an error, a path, tool
/// arguments or a provider response: it is content.
struct Fields {
    metadata: Value,
    content: Map<String, Value>,
}
impl Fields {
    fn new(metadata: Value) -> Self {
        Self {
            metadata,
            content: Map::new(),
        }
    }
    fn content(&mut self) -> Option<Vec<u8>> {
        let content = std::mem::take(&mut self.content);
        (!content.is_empty()).then(|| Value::Object(content).to_string().into_bytes())
    }
    fn metric(&mut self, field: &Field, value: Value) {
        if matches!(
            field.name(),
            "required_json_bytes"
                | "selected_history_json_bytes"
                | "optional_context_json_bytes"
                | "system_bytes"
                | "project_bytes"
                | "team_bytes"
                | "control_bytes"
                | "tool_description_bytes"
                | "tool_schema_bytes"
                | "goal_bytes"
                | "current_turn_bytes"
                | "tool_result_bytes"
                | "envelope_and_retained_bytes"
                | "estimated_input_tokens"
                | "actual_input_tokens"
                | "cost_microusd"
                | "previous_bytes"
                | "shared_bytes"
                | "instructions_changed"
                | "omitted"
                | "request_index"
                | "elapsed_ms"
                | "elapsed_us"
                | "elapsed_s"
                | "delay_ms"
                | "queued_ms"
                | "idle_ms"
                | "idle_seconds"
                | "attempt"
                | "attempts"
                | "bytes"
                | "body_bytes"
                | "response_bytes"
                | "stdout_bytes"
                | "stderr_bytes"
                | "result_bytes"
                | "limit_bytes"
                | "input_tokens"
                | "cached_input_tokens"
                | "output_tokens"
                | "total_tokens"
                | "estimated_tokens"
                | "available_input_tokens"
                | "max_output_tokens"
                | "window_tokens"
                | "protocol_reserve_tokens"
                | "messages"
                | "advertised"
                | "tools"
                | "model_calls"
                | "event_count"
                | "count"
                | "lines"
                | "new_lines"
                | "omitted_lines"
                | "examined_lines"
                | "matches"
                | "files"
                | "file_count"
                | "replacements"
                | "replacement_index"
                | "status"
                | "exit_code"
                | "os_code"
                | "arg_count"
                | "duplicates"
                | "unread"
                | "turns"
                | "rows"
                | "ok"
                | "success"
                | "retry_safe"
                | "truncated"
                | "changed"
                | "published"
                | "received"
                | "persisted"
                | "for_edit"
                | "worker"
                | "automatic"
                | "restored"
                | "output"
        ) {
            self.metadata[field.name()] = value;
        } else {
            self.content.insert(field.name().into(), value);
        }
    }
}
impl Visit for Fields {
    fn record_u64(&mut self, f: &Field, v: u64) {
        self.metric(f, v.into());
    }
    fn record_i64(&mut self, f: &Field, v: i64) {
        self.metric(f, v.into());
    }
    fn record_bool(&mut self, f: &Field, v: bool) {
        self.metric(f, v.into());
    }
    fn record_str(&mut self, f: &Field, v: &str) {
        if matches!(
            (f.name(), v),
            (
                "decision",
                "pause"
                    | "continue"
                    | "replan"
                    | "allow"
                    | "deny"
                    | "ready_to_commit"
                    | "verified_complete"
                    | "no_active_assignment"
            ) | (
                "reason",
                "repeated_source_coverage"
                    | "unchanged_diagnostics"
                    | "unchanged_team"
                    | "incomplete_stop"
                    | "stalled"
                    | "index_unavailable"
            ) | ("stage", "before_publication" | "after_publication")
                | ("adapter", "chat" | "responses")
                | (
                    "tools_change",
                    "stable" | "order" | "selection" | "definitions"
                )
                | (
                    "outcome",
                    "Inserted"
                        | "Updated"
                        | "Protected"
                        | "Disabled"
                        | "Duplicate"
                        | "Stale"
                        | "Unchanged"
                )
                | (
                    "status" | "outcome",
                    "failed" | "success" | "cancelled" | "completed" | "timeout"
                )
                | (
                    "tool" | "kind",
                    "read"
                        | "read_batch"
                        | "grep"
                        | "glob"
                        | "symbols"
                        | "edit"
                        | "write"
                        | "apply_patch"
                        | "exec"
                        | "shell"
                        | "agent_start"
                        | "agent_wait"
                        | "agent_accept"
                        | "other"
                )
        ) {
            self.metadata[f.name()] = v.into();
        } else if f.name() != "event" {
            self.content.insert(f.name().into(), v.into());
        }
    }
    fn record_debug(&mut self, f: &Field, v: &dyn fmt::Debug) {
        self.content
            .insert(f.name().into(), format!("{v:?}").into());
    }
}
