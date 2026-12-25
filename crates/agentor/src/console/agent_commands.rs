use std::io::{self, Write};

use agentor_protocol::{DialogueMessage, QuestionId, SessionCommand, SessionPhase};
use agentor_runtime::{
    BootstrapOptions,
    coordination::{AgentStatus, Coordination},
    team::{AgentIdentityId, AgentInstanceId, Member},
};
use agentor_tui::{TerminalEvent, TerminalRenderer};

const USAGE: &str = "Usage: /agent [list | worktrees | open <id> [profile] [--identity <name>] | start <id> <prompt> | status <id> | answer <id> <question-id> [answer] | resume <id> | cancel <id> | close <id>]";

pub(super) struct AgentCommands(Coordination);

impl AgentCommands {
    pub(super) fn new(coordination: Coordination) -> Self {
        Self(coordination)
    }

    pub(super) async fn handle(
        &self,
        argument: &str,
        bootstrap: BootstrapOptions<'_>,
        output: &mut impl Write,
    ) -> io::Result<()> {
        let mut renderer = TerminalRenderer::new(output);
        if argument.trim() == "worktrees" {
            return match self.0.worker_checkouts(bootstrap.policy) {
                Ok(checkouts) if checkouts.is_empty() => renderer.render(TerminalEvent::Result(
                    "No retained worker checkouts in this conversation.",
                )),
                Ok(checkouts) => {
                    for checkout in checkouts {
                        renderer.render(TerminalEvent::Result(&format!(
                            "{:?} · {} · {}",
                            checkout.id,
                            checkout.path.display(),
                            checkout.reason
                        )))?;
                    }
                    Ok(())
                }
                Err(error) => renderer.render(TerminalEvent::Error(&error.to_string())),
            };
        }
        if !self.0.team().exists() {
            return renderer.render(TerminalEvent::Error(
                "Use /team create <goal> before opening background agents.",
            ));
        }
        let (action, arguments) = split_word(argument);
        let (name, rest) = split_word(arguments);
        let id = AgentInstanceId(name.into());
        let started = || format!("Started background turn for {name:?}.");
        let result = match action {
            "" | "list" if name.is_empty() => {
                let agents = match self.0.list() {
                    Ok(agents) => agents,
                    Err(error) => return renderer.render(TerminalEvent::Error(&error.to_string())),
                };
                if agents.is_empty() {
                    return renderer.render(TerminalEvent::Result("No open background agents."));
                }
                for agent in agents {
                    renderer
                        .render(TerminalEvent::Result(&summary(&agent.member, &agent.phase)))?;
                }
                return Ok(());
            }
            "open" if !name.is_empty() => {
                let (profile, identity) =
                    match rest.split_whitespace().collect::<Vec<_>>().as_slice() {
                        [] => (None, None),
                        [profile] if !profile.starts_with("--") => (Some(*profile), None),
                        ["--identity", identity] if !identity.starts_with("--") => {
                            (None, Some(*identity))
                        }
                        [profile, "--identity", identity]
                            if !profile.starts_with("--") && !identity.starts_with("--") =>
                        {
                            (Some(*profile), Some(*identity))
                        }
                        _ => return renderer.render(TerminalEvent::Error(USAGE)),
                    };
                let agent = match identity {
                    Some(identity) => {
                        self.0
                            .open_named(id, bootstrap, profile, AgentIdentityId(identity.into()))
                    }
                    None => self.0.open(id, bootstrap, profile),
                };
                agent.map(|agent| format!("Opened {}", summary(&agent.member, &agent.phase)))
            }
            "start" if !name.is_empty() && !rest.is_empty() => self
                .0
                .start(&id, SessionCommand::Send(rest.into()))
                .map(|()| started()),
            "status" if !name.is_empty() && rest.is_empty() => self.0.status(&id).await.map(status),
            "answer" if !name.is_empty() && !rest.is_empty() => {
                let (number, text) = split_word(rest);
                let Ok(number) = number.parse() else {
                    return renderer.render(TerminalEvent::Error(USAGE));
                };
                self.0
                    .answer(&id, QuestionId(number), text)
                    .map(|()| started())
            }
            "cancel" if !name.is_empty() && rest.is_empty() => self
                .0
                .cancel(&id)
                .await
                .map(|()| format!("Cancelled background turn for {name:?}.")),
            "resume" if !name.is_empty() && rest.is_empty() => self
                .0
                .start(&id, SessionCommand::Resume)
                .map(|()| started()),
            "close" if !name.is_empty() && rest.is_empty() => self
                .0
                .close(&id)
                .map(|()| format!("Closed background agent {name:?}.")),
            _ => return renderer.render(TerminalEvent::Error(USAGE)),
        };
        match result {
            Ok(message) => renderer.render(TerminalEvent::Result(&message)),
            Err(error) => renderer.render(TerminalEvent::Error(&error.to_string())),
        }
    }
}

fn split_word(argument: &str) -> (&str, &str) {
    let argument = argument.trim();
    argument
        .split_once(char::is_whitespace)
        .map_or((argument, ""), |(first, rest)| (first, rest.trim_start()))
}

fn summary(member: &Member, phase: &SessionPhase) -> String {
    let phase = match phase {
        SessionPhase::Idle => "idle",
        SessionPhase::Running => "running",
        SessionPhase::WaitingForAnswer(_) => "waiting for an answer",
        SessionPhase::AnswerRecorded(_) => "answer recorded",
        SessionPhase::Failed => "failed",
    };
    format!(
        "{:?} · {} · {phase}",
        member.instance_id.0, member.profile_id.0
    )
}

fn status(AgentStatus { member, snapshot }: AgentStatus) -> String {
    let mut status = summary(&member, &snapshot.phase);
    if let SessionPhase::WaitingForAnswer(question) = snapshot.phase {
        status.push_str(&format!("\nQuestion {}: {}", question.id.0, question.text));
        for (index, option) in question.options.iter().enumerate() {
            status.push_str(&format!("\n  {}. {}", index + 1, option.label));
        }
    } else if !snapshot.partial_answer.is_empty() {
        status.push('\n');
        status.push_str(&snapshot.partial_answer);
    } else if let Some(DialogueMessage::Agent(answer)) = snapshot.messages.last() {
        status.push('\n');
        status.push_str(answer);
    }
    status
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentor_runtime::{Runtime, read_only_policy};
    use std::{fs, path::Path, sync::Arc};

    #[tokio::test]
    async fn open_list_and_close_agents_on_the_shared_team() {
        let directory = tempfile::tempdir().unwrap();
        fs::write(
            directory.path().join("config.toml"),
            "[defaults]\nmodel = 'fixture/default'\n[providers.fixture]\ntype = 'openai-compatible'\n\
             base_url = 'http://127.0.0.1:1/v1'\napi_key = 'fixture'\n[providers.fixture.models.default]\nid = 'test'\n",
        ).unwrap();
        let runtime = Arc::new(Runtime::default());
        let team = runtime.coordination().team();
        team.create("Inspect").unwrap();
        for (command, expected) in [
            ("list", "No open background agents."),
            ("open reader", "Opened \"reader\""),
            ("status reader", "idle"),
            ("answer reader 1 yes", "is not waiting for an answer"),
            ("cancel reader", "has no turn to cancel"),
            ("close reader", "Closed background agent \"reader\""),
            ("open named --identity project/reviewer", "Opened \"named\""),
            ("close named", "Closed background agent \"named\""),
            ("list", "No open background agents."),
        ] {
            let mut output = Vec::new();
            AgentCommands::new(runtime.coordination())
                .handle(
                    command,
                    BootstrapOptions {
                        directory: directory.path(),
                        home: None,
                        config_path: Some(Path::new("config.toml")),
                        profile: None,
                        policy: read_only_policy(),
                        environment: None,
                    },
                    &mut output,
                )
                .await
                .unwrap();
            let output = String::from_utf8(output).unwrap();
            assert!(output.contains(expected), "{command}: {output}");
        }
        assert!(
            team.members()
                .unwrap()
                .iter()
                .any(|member| member.instance_id.0 == "reader")
        );
        assert!(team.members().unwrap().iter().any(|member| {
            member.instance_id.0 == "named"
                && member
                    .identity_id
                    .as_ref()
                    .is_some_and(|id| id.0 == "project/reviewer")
        }));
    }
}
