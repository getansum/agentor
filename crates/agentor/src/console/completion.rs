//! Resolve the current argument from local state. The editor owns matching and selection.
use super::{
    background_turn::BackgroundTurns,
    catalog::{Availability, COMMANDS, Source, Spec},
    mode, task_commands,
};
use agentor_protocol::ReasoningEffort;
use agentor_runtime::{SessionHandle, interactive::InteractiveSessions, tasks::TaskStatus};
use agentor_tui::{Candidate, Completions, Suggest};

fn choices(values: impl Iterator<Item = impl AsRef<str>>, current: Option<&str>) -> Vec<Candidate> {
    let mut items: Vec<_> = values.map(|v| Candidate::new(v.as_ref(), "")).collect();
    items.push(Candidate::new("default", "Use configured default"));
    for item in &mut items {
        if item.value == current.unwrap_or("default") {
            item.detail = "✓ current".into();
        }
    }
    items
}

pub(super) fn provider(
    session: &SessionHandle,
    manager: Option<&InteractiveSessions>,
    turns: &BackgroundTurns,
    recent: &[&'static str],
) -> (Suggest, String) {
    let mut label = String::new();
    let mut data = Data {
        mode: session
            .permission_policy()
            .ok()
            .map(|policy| mode::name(policy.mode())),
        turns: Some(Box::new(turns.choices())),
        recent: recent.to_vec(),
        ..Default::default()
    };
    if let Some(manager) = manager {
        data.models = choices(manager.models(), manager.model());
        for item in &mut data.models {
            if let Some(detail) = manager.model_detail(&item.value) {
                if !item.detail.is_empty() {
                    item.detail.push_str(" · ");
                }
                item.detail.push_str(&detail);
                item.search_detail = true;
            }
        }
        data.models
            .push(Candidate::new("info", "Show model limits and sources"));
        data.models
            .push(Candidate::new("refresh", "Reload provider models"));
        data.efforts = choices(
            manager
                .current_reasoning_efforts()
                .into_iter()
                .map(ReasoningEffort::as_str),
            manager
                .current_reasoning_effort()
                .map(ReasoningEffort::as_str),
        );
        data.profiles = choices(manager.profiles(), manager.profile());
        let mut sessions = manager.list().unwrap_or_default();
        // Goal tools can update the catalog title without changing the open handle.
        let current = sessions
            .iter()
            .find(|e| e.id == manager.current().id)
            .unwrap_or(manager.current());
        label = format!("#{} · {}", current.number, current.title);
        sessions.sort_by_key(|entry| std::cmp::Reverse((entry.last_active, entry.number)));
        data.sessions = sessions
            .into_iter()
            .map(|entry| {
                let mut item = searchable(entry.number.to_string(), entry.title);
                if entry.number == manager.current().number {
                    item.detail.insert_str(0, "✓ current · ");
                }
                item
            })
            .collect();
        data.others = manager.background_sessions();
    }
    let session = session.clone();
    (
        Box::new(move |line, running| data.complete(&session, line, running)),
        label,
    )
}

fn searchable(value: String, detail: String) -> Candidate {
    Candidate {
        value,
        detail,
        search_detail: true,
        append_space: false,
    }
}

type TurnChoices = Box<dyn Fn(&str) -> Vec<Candidate> + Send>;
#[derive(Default)]
struct Data {
    mode: Option<&'static str>,
    models: Vec<Candidate>,
    efforts: Vec<Candidate>,
    profiles: Vec<Candidate>,
    sessions: Vec<Candidate>,
    others: Vec<(i64, SessionHandle)>,
    turns: Option<TurnChoices>,
    recent: Vec<&'static str>,
}

fn split(line: &str) -> (&str, &str) {
    line.split_once(char::is_whitespace)
        .map_or((line, ""), |(token, tail)| (token, tail.trim_start()))
}

impl Data {
    fn complete(&self, session: &SessionHandle, line: &str, running: bool) -> Option<Completions> {
        let text = line.trim_start();
        if !text.starts_with('/') {
            return None;
        }
        let (name, mut rest) = split(text);
        let Some(root) = COMMANDS.iter().find(|c| c.name == name) else {
            if name != text || name[1..].contains(['/', '\\']) {
                return None;
            }
            let mut items: Vec<_> = COMMANDS
                .iter()
                .map(|c| {
                    let detail = if running && c.during_turn("") == Availability::Idle {
                        format!("Idle only · {}", c.description)
                    } else if self.recent.contains(&c.name) {
                        format!("{} · recent", c.description)
                    } else {
                        c.description.into()
                    };
                    let mut item = Candidate::new(c.name, detail);
                    item.append_space = !c.args.is_empty();
                    item
                })
                .collect();
            if name == "/" {
                items.sort_by_key(|c| {
                    if running
                        && let Some(index) = [
                            "/question",
                            "/next",
                            "/queue",
                            "/cancel",
                            "/model",
                            "/new",
                            "/resume",
                            "/now",
                        ]
                        .iter()
                        .position(|&name| name == c.value)
                    {
                        return index;
                    }
                    self.recent
                        .iter()
                        .position(|&n| n == c.value)
                        .map_or(usize::MAX, |i| i + 8)
                });
            }
            return Some(Completions {
                start: line.len() - text.len(),
                items,
                ..Default::default()
            });
        };
        let mut spec = root;
        let mut path = name.to_owned();
        while let Source::Choices(options) = spec.source {
            let (word, tail) = split(rest);
            let Some(child) = options.iter().find(|c| c.name == word) else {
                break;
            };
            path.push(' ');
            path.push_str(word);
            rest = tail;
            spec = child;
        }
        let mut hint = if spec.args.is_empty() {
            spec.description.to_owned()
        } else {
            format!("{path} {} · {}", spec.args, spec.description)
        };
        if running {
            match root.during_turn(split(text).1) {
                Availability::Idle => hint = format!("Wait for completion or /cancel · {hint}"),
                Availability::Choose => hint = format!("Choose when to apply · {hint}"),
                Availability::Now => (),
            }
        }
        let multi = matches!(name, "/wait-any" | "/wait-all");
        let mut items = self.values(session, spec, name);
        if multi && let Some((done, last)) = rest.rsplit_once(char::is_whitespace) {
            items.retain(|item| !done.split_whitespace().any(|id| id == item.value));
            rest = last;
        }
        if matches!(spec.source, Source::Agents) && rest.contains(char::is_whitespace) {
            items.clear();
        }
        let exact = !rest.is_empty() && items.iter().any(|c| c.value == rest);
        if exact {
            items.clear();
        }
        let optional = spec.args.starts_with('[') || multi && text.split_whitespace().count() > 1;
        Some(Completions {
            start: line.len() - rest.len(),
            hint,
            items,
            prepend_space: rest.is_empty() && !line.ends_with(char::is_whitespace),
            submit_as_typed: exact || rest.is_empty() && optional,
        })
    }

    fn values(&self, session: &SessionHandle, spec: &Spec, root: &str) -> Vec<Candidate> {
        match spec.source {
            Source::Text => Vec::new(),
            Source::Choices(options) => options
                .iter()
                .map(|c| {
                    let mut item = Candidate::new(c.name, c.description);
                    item.append_space = !c.args.is_empty();
                    if root == "/mode" && self.mode == Some(c.name) {
                        item.detail.insert_str(0, "✓ current · ");
                    }
                    item
                })
                .collect(),
            Source::Models => self.models.clone(),
            Source::Efforts => self.efforts.clone(),
            Source::Profiles => self.profiles.clone(),
            Source::Sessions => self.sessions.clone(),
            Source::Queue => session
                .pending_input()
                .snapshot()
                .1
                .into_iter()
                .map(|m| searchable(m.id.to_string(), m.text.chars().take(160).collect()))
                .collect(),
            Source::Agents => session
                .coordination()
                .list()
                .unwrap_or_default()
                .into_iter()
                .map(|a| Candidate::new(a.member.instance_id.0, a.member.profile_id.0))
                .collect(),
            Source::Turns => self
                .turns
                .as_ref()
                .map_or_else(Vec::new, |choices| choices(spec.name)),
            Source::Tasks => {
                let mut items = Vec::new();
                if root == "/stop" && session.pending_wakeup().is_some() {
                    items.push(Candidate::new("wake", "Cancel automatic continuation"));
                }
                for owner in std::iter::once(session).chain(self.others.iter().map(|(_, s)| s)) {
                    for task in owner.list_tasks().unwrap_or_default() {
                        if root == "/stop"
                            && !matches!(task.status, TaskStatus::Queued | TaskStatus::Running)
                        {
                            continue;
                        }
                        let label = owner
                            .process_label(task.key.identity())
                            .unwrap_or_else(|| task.info.initiator.to_string());
                        items.push(searchable(
                            task_commands::label(task.key),
                            format!("{:?} · {label}", task.status),
                        ));
                    }
                }
                items
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentor_runtime::{BootstrapOptions, application::SessionServices, read_only_policy};
    use std::path::Path;

    #[test]
    fn effort_completion_uses_the_current_models_levels() -> Result<(), Box<dyn std::error::Error>>
    {
        let dir = tempfile::tempdir()?;
        std::fs::write(
            dir.path().join("config.toml"),
            r#"
[defaults]
model = "fixture/default"
[providers.fixture]
type = "openai-compatible"
base_url = "http://127.0.0.1:1/v1"
api_key = "fixture"
discovery = false
[providers.fixture.models.default]
id = "local"
reasoning_effort = "low"
reasoning_efforts = ["low", "high"]
"#,
        )?;
        let (manager, view) = InteractiveSessions::open(
            BootstrapOptions {
                directory: dir.path(),
                home: Some(dir.path()),
                config_path: Some(Path::new("config.toml")),
                profile: None,
                policy: read_only_policy(),
                environment: None,
            },
            SessionServices::default(),
            None,
        )?;
        let turns = BackgroundTurns::new(Default::default());
        let (suggest, _) = provider(&view.session, Some(&manager), &turns, &[]);
        let completion = suggest("/effort ", true).ok_or("missing effort completion")?;
        let values: Vec<_> = completion
            .items
            .iter()
            .map(|item| item.value.as_str())
            .collect();
        assert_eq!(values, ["low", "high", "default"]);
        assert_eq!(completion.items[0].detail, "✓ current");
        assert!(completion.submit_as_typed);
        assert!(
            suggest("/effort high", true)
                .ok_or("missing hint for an explicit effort")?
                .hint
                .contains("Choose when to apply")
        );
        Ok(())
    }
}
