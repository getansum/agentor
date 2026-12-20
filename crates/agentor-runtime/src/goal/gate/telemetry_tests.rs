use std::sync::{Arc, Mutex};

use agentor_diagnostics::{Event, Metadata, Subscriber, field, span};
use serde_json::{Value, json};

use super::tests::{fixture, observe};

#[derive(Clone, Default)]
struct Pauses(Arc<Mutex<Vec<Value>>>);

struct Fields(Value);

impl field::Visit for Fields {
    fn record_str(&mut self, field: &field::Field, value: &str) {
        self.0[field.name()] = value.into();
    }

    fn record_debug(&mut self, field: &field::Field, value: &dyn std::fmt::Debug) {
        self.record_str(field, &format!("{value:?}"));
    }
}

impl Subscriber for Pauses {
    fn enabled(&self, _: &Metadata<'_>) -> bool {
        true
    }

    fn event(&self, event: &Event<'_>) {
        let mut fields = Fields(json!({}));
        event.record(&mut fields);
        if fields.0["decision"] == "pause" {
            self.0.lock().unwrap().push(fields.0);
        }
    }

    fn new_span(&self, _: &span::Attributes<'_>) -> span::Id {
        span::Id::from_u64(1)
    }
    fn record(&self, _: &span::Id, _: &span::Record<'_>) {}
    fn record_follows_from(&self, _: &span::Id, _: &span::Id) {}
    fn enter(&self, _: &span::Id) {}
    fn exit(&self, _: &span::Id) {}
}

fn assert_pause(reason: &str, run: impl FnOnce(&Pauses)) {
    let pauses = Pauses::default();
    agentor_diagnostics::subscriber::with_default(pauses.clone(), || run(&pauses));
    assert_eq!(
        *pauses.0.lock().unwrap(),
        [json!({"event":"completion_gate", "decision":"pause", "reason":reason})]
    );
}

#[test]
fn stalled_observations_emit_one_pause_with_only_the_reason_code() {
    for (tool, result, reason) in [
        (
            "read",
            json!({"lines":[{"number":1,"text":"private"}]}),
            "repeated_source_coverage",
        ),
        ("shell", json!({"exit_code":1}), "unchanged_diagnostics"),
        ("team_board", json!({}), "unchanged_team"),
        ("glob", json!({"paths":["private"]}), "stalled"),
    ] {
        assert_pause(reason, |_| {
            let (mut gate, mut session) = fixture();
            for i in 0..=8 {
                observe(&mut gate, tool, json!({"path":"private"}), result.clone());
                assert_eq!(gate.before_model(&mut session).is_err(), i == 8);
                assert_eq!(gate.replanned, i >= 4);
                if i == 4 && tool != "read" {
                    assert_eq!(gate.replan_hint().0, reason);
                }
            }
        });
    }
}

#[test]
fn incomplete_stop_takes_priority_over_the_previous_observation() {
    assert_pause("incomplete_stop", |_| {
        let (mut gate, mut session) = fixture();
        observe(&mut gate, "team_board", json!({}), json!({}));
        gate.before_model(&mut session).unwrap();
        for i in 1..=4 {
            gate.retry_stop(&mut session, "interim report");
            assert_eq!(gate.before_model(&mut session).is_err(), i == 4);
            assert!(
                !gate.replanned,
                "completion must not set the observation warning flag"
            );
        }
    });
}

#[test]
fn team_hint_prioritizes_unread_then_submitted_work() {
    let (mut gate, _) = fixture();
    observe(&mut gate, "team_board", json!({}), json!({}));
    gate.observe_pending(1, (0, 1));
    assert!(gate.replan_hint().1.contains("team_receive"));
    gate.observe_pending(0, (0, 1));
    assert!(gate.replan_hint().1.contains("submitted work"));
    gate.observe_pending(0, (0, 0));
    assert!(gate.replan_hint().1.contains("agent_wait"));
}

#[test]
fn unavailable_index_emits_a_single_pause_even_at_stall_limit() {
    assert_pause("index_unavailable", |_| {
        let (mut gate, mut session) = fixture();
        gate.repeats = 7;
        gate.seen.mark_unavailable();
        gate.before_model(&mut session).unwrap_err();
    });
}

#[test]
fn steering_and_team_input_defer_the_pause_without_resetting_the_streak() {
    assert_pause("stalled", |pauses| {
        let (mut gate, mut session) = fixture();
        gate.repeats = 7;
        gate.before_model_with_input(&mut session, true).unwrap();
        gate.observe_pending(1, (0, 0));
        gate.before_model(&mut session).unwrap();
        assert!(pauses.0.lock().unwrap().is_empty());
        gate.before_model(&mut session).unwrap_err();
    });
}
