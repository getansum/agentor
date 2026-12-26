//! Request-only facts about where the session runs: who drives it, which model
//! answers, what access it has. The host states the current values before each
//! model request; the session reports them with the request and names the ones
//! that changed since the model last answered. Nothing here is journaled.

/// One fact the host states about the session's surroundings.
///
/// The value is host-authored, single-line text. Never interpolate project
/// files, tool results or model output into it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnvironmentFact {
    pub name: &'static str,
    pub value: String,
}

impl EnvironmentFact {
    pub fn new(name: &'static str, value: impl Into<String>) -> Self {
        Self {
            name,
            value: value.into(),
        }
    }
}

#[derive(Default)]
pub(super) struct EnvironmentState {
    current: Vec<EnvironmentFact>,
    /// The facts sent with the last request the model answered. In memory
    /// only: a restored session reports the state without a change note.
    acknowledged: Option<Vec<EnvironmentFact>>,
}

impl EnvironmentState {
    pub(super) fn set(&mut self, facts: Vec<EnvironmentFact>) {
        self.current = facts;
    }

    /// The model answered a request that carried the current facts.
    pub(super) fn acknowledge(&mut self) {
        if self.acknowledged.as_ref() != Some(&self.current) {
            self.acknowledged = Some(self.current.clone());
        }
    }

    pub(super) fn acknowledged(&self) -> Option<&[EnvironmentFact]> {
        self.acknowledged.as_deref()
    }

    /// Continue from what another session of the same conversation told the model.
    pub(super) fn inherit(&mut self, acknowledged: Option<Vec<EnvironmentFact>>) {
        self.acknowledged = acknowledged;
    }

    /// The current facts, empty without any. The text changes only with a fact.
    pub(super) fn state(&self) -> String {
        if self.current.is_empty() {
            return String::new();
        }
        let mut text = String::from("Session environment: ");
        for (index, fact) in self.current.iter().enumerate() {
            if index != 0 {
                text.push_str("; ");
            }
            text.push_str(fact.name);
            text.push('=');
            text.push_str(&fact.value);
        }
        text.push('.');
        text
    }

    /// Names the facts that changed since the model last answered, empty without
    /// any. It disappears after the answer, so it must not precede the conversation.
    pub(super) fn changes(&self) -> String {
        let changes: Vec<_> = self
            .acknowledged
            .iter()
            .flatten()
            // Access remains in the current status, not in a change announcement.
            .filter(|seen| seen.name != "access_mode")
            .filter_map(|seen| {
                let now = self.current.iter().find(|fact| fact.name == seen.name)?;
                (now.value != seen.value)
                    .then(|| format!("{} was {}, now {}", seen.name, seen.value, now.value))
            })
            .collect();
        if changes.is_empty() {
            return String::new();
        }
        format!(
            "Changed since your previous response: {}. Earlier refusals or assumptions based on the old values may no longer hold.",
            changes.join("; ")
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts(role: &str, access: &str) -> Vec<EnvironmentFact> {
        vec![
            EnvironmentFact::new("role", role),
            EnvironmentFact::new("access_mode", access),
        ]
    }

    #[test]
    fn reports_the_state_and_names_a_change_until_the_model_answers() {
        let mut state = EnvironmentState::default();
        assert_eq!(state.state(), "");
        assert_eq!(state.changes(), "");

        state.set(facts("primary", "read_only"));
        assert_eq!(
            state.state(),
            "Session environment: role=primary; access_mode=read_only."
        );
        assert_eq!(state.changes(), "");
        state.acknowledge();

        state.set(facts("primary", "read_write"));
        assert_eq!(state.changes(), "");
        state.set(facts("worker", "read_write"));
        let changed = state.changes();
        assert!(
            changed
                .starts_with("Changed since your previous response: role was primary, now worker.")
        );
        // A failed or retried request keeps the note.
        assert_eq!(state.changes(), changed);

        state.acknowledge();
        assert_eq!(
            state.state(),
            "Session environment: role=worker; access_mode=read_write."
        );
        assert_eq!(state.changes(), "");
    }

    #[test]
    fn a_replacement_session_inherits_what_the_model_was_told() {
        let mut previous = EnvironmentState::default();
        previous.set(facts("primary", "read_only"));
        previous.acknowledge();

        let mut replacement = EnvironmentState::default();
        replacement.inherit(previous.acknowledged().map(<[_]>::to_vec));
        replacement.set(facts("worker", "bypass"));
        assert!(
            replacement
                .changes()
                .contains("role was primary, now worker")
        );
    }
}
