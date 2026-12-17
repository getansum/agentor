use std::collections::BTreeSet;
use std::io::{self, Write};

use agentor_runtime::team::{
    AgentInstanceId, DirectMessage, Member, WorkItemId, WorkItemSpec, WorkOutcome, WorkStatus,
};
use agentor_runtime::team::{LocalTeam, LocalTeamError, LocalWorkItem};
use agentor_tui::{TerminalEvent, TerminalRenderer};
use thiserror::Error;

const ADD_AFTER_USAGE: &str =
    "Usage: /team add-after <id> --dep <id> [--dep <id> ...] -- <expected result>";

#[derive(Debug, Error)]
pub(super) enum TeamBoardError {
    #[error("{ADD_AFTER_USAGE}")]
    InvalidAddAfter,
    #[error("Usage: /team item <id>")]
    InvalidItem,
    #[error("Usage: /team claim <id>")]
    InvalidClaim,
    #[error("Usage: /team assign <id> <member>")]
    InvalidAssign,
    #[error("Usage: /team unassign <id>")]
    InvalidUnassign,
    #[error("Usage: /team retry <id>")]
    InvalidRetry,
    #[error("Usage: /team complete-as <member> <id> <result>")]
    InvalidCompleteAs,
    #[error("Usage: /team fail-as <member> <id> <reason>")]
    InvalidFailAs,
    #[error("Usage: /team add-member <name>")]
    InvalidAddMember,
    #[error("Usage: /team send <from> <to> <message>")]
    InvalidSend,
    #[error("Usage: /team receive <name>")]
    InvalidReceive,
    #[error("Usage: /team peek <name>")]
    InvalidPeek,
    #[error("duplicate dependency {:?}", .0.0)]
    DuplicateDependency(WorkItemId),
    #[error(transparent)]
    Runtime(#[from] LocalTeamError),
    #[error(transparent)]
    Coordination(#[from] agentor_runtime::coordination::CoordinationError),
    #[error(transparent)]
    Output(#[from] io::Error),
}

fn manual_members(members: &[Member]) -> String {
    let names: Vec<_> = members.iter().map(|member| &member.instance_id.0).collect();
    format!("Manual members: {names:?}. No one is started or woken.")
}

enum MailAction {
    Receive,
    Peek,
}

/// Console parser and renderer for the runtime's shared team.
#[cfg_attr(test, derive(Default))]
pub(super) struct TeamBoard(LocalTeam);

impl TeamBoard {
    pub(super) fn new(team: LocalTeam) -> Self {
        Self(team)
    }

    pub(super) fn show_agents(&self, model: &str, output: &mut impl Write) -> io::Result<()> {
        let mut renderer = TerminalRenderer::new(output);
        renderer.render(TerminalEvent::Result(&format!("Primary agent · {model}")))?;
        if self.0.exists() {
            let members = match self.0.members() {
                Ok(members) => members,
                Err(error) => return renderer.render(TerminalEvent::Error(&error.to_string())),
            };
            renderer.render(TerminalEvent::Result(&manual_members(&members)))?;
        }
        Ok(())
    }

    #[cfg(test)]
    fn command(&mut self, argument: &str, output: &mut impl Write) -> io::Result<()> {
        let team = self.0.clone();
        self.dispatch(argument, output, |goal| Ok(team.create(goal)?))
    }

    pub(super) fn dispatch(
        &mut self,
        argument: &str,
        output: &mut impl Write,
        create: impl FnOnce(&str) -> Result<(), TeamBoardError>,
    ) -> io::Result<()> {
        let argument = argument.trim();
        let (action, details) = split_word(argument);
        let result = match action {
            "" | "show" if details.is_empty() => self.show(output).map(|()| None),
            "item" => self.show_item(details).map(Some),
            "ready" if details.is_empty() => self.show_ready(output).map(|()| None),
            "create" => create(details).map(|()| Some("Team created.".into())),
            "add" => {
                let (id, expected) = split_word(details);
                self.add(WorkItemId(id.into()), expected)
                    .map(|()| Some("Work item added.".into()))
            }
            "add-after" => self
                .add_after(details)
                .map(|()| Some("Work item added.".into())),
            "claim" => self.claim(details).map(Some),
            "assign" => self.assign(details).map(Some),
            "unassign" => self.unassign(details).map(Some),
            "retry" => self.retry(details).map(Some),
            "complete" => self.finish(details, WorkOutcome::Completed, None).map(Some),
            "fail" => self.finish(details, WorkOutcome::Failed, None).map(Some),
            "complete-as" | "fail-as" => {
                let (member, rest) = split_word(details);
                let outcome = if action == "complete-as" {
                    WorkOutcome::Completed
                } else {
                    WorkOutcome::Failed
                };
                self.finish(rest, outcome, Some(member)).map(Some)
            }
            "add-member" => self.add_member(details).map(Some),
            "send" => self.send(details).map(Some),
            "receive" => self.read_mail(details, MailAction::Receive).map(Some),
            "peek" => self.read_mail(details, MailAction::Peek).map(Some),
            _ => {
                return TerminalRenderer::new(output).render(TerminalEvent::Error(
                    "Usage: /team [show | item <id> | ready | create <goal> | \
                     add <id> <expected result> | \
                     add-after <id> --dep <id> [--dep <id> ...] -- <expected result> | \
                     claim <id> | assign <id> <member> | unassign <id> | complete <id> <result> | \
                     fail <id> <reason> | retry <id> | complete-as <member> <id> <result> | \
                     fail-as <member> <id> <reason> | \
                     add-member <name> | send <from> <to> <message> | receive <name> | peek <name>]",
                ));
            }
        };
        let mut renderer = TerminalRenderer::new(output);
        match result {
            Ok(Some(message)) => renderer.render(TerminalEvent::Result(&message)),
            Ok(None) => Ok(()),
            Err(TeamBoardError::Output(error)) => Err(error),
            Err(error) => renderer.render(TerminalEvent::Error(&error.to_string())),
        }
    }

    /// Creates an empty board with a local coordinator. An existing team is kept intact.
    #[cfg(test)]
    pub(super) fn create(&mut self, goal: &str) -> Result<(), TeamBoardError> {
        Ok(self.0.create(goal)?)
    }

    /// Adds an open item without dependencies. IDs are compared exactly by `Team`.
    pub(super) fn add(&self, id: WorkItemId, expected_result: &str) -> Result<(), TeamBoardError> {
        self.add_item(id, expected_result, BTreeSet::new())
    }

    fn add_after(&self, details: &str) -> Result<(), TeamBoardError> {
        let (id, mut rest) = split_word(details);
        let mut dependencies = BTreeSet::new();
        loop {
            let (option, value) = split_word(rest);
            match option {
                "--dep" if !value.is_empty() => {
                    let (dependency, remaining) = split_word(value);
                    if !dependencies.insert(WorkItemId(dependency.into())) {
                        return Err(TeamBoardError::DuplicateDependency(WorkItemId(
                            dependency.into(),
                        )));
                    }
                    rest = remaining;
                }
                "--" if !dependencies.is_empty() => {
                    return self.add_item(WorkItemId(id.into()), value, dependencies);
                }
                _ => return Err(TeamBoardError::InvalidAddAfter),
            }
        }
    }

    fn add_item(
        &self,
        id: WorkItemId,
        expected_result: &str,
        dependencies: BTreeSet<WorkItemId>,
    ) -> Result<(), TeamBoardError> {
        self.0.add(WorkItemSpec {
            id,
            expected_result: expected_result.into(),
            dependencies,
        })?;
        Ok(())
    }

    // Existing commands report the missing board before checking their syntax.
    fn require_team(&self) -> Result<(), TeamBoardError> {
        if !self.0.exists() {
            return Err(LocalTeamError::NoTeam.into());
        }
        Ok(())
    }

    fn claim(&self, details: &str) -> Result<String, TeamBoardError> {
        self.require_team()?;
        let (id, rest) = split_word(details);
        if id.is_empty() || !rest.is_empty() {
            return Err(TeamBoardError::InvalidClaim);
        }
        let coordinator = self.0.claim(&WorkItemId(id.into()))?;
        Ok(format!(
            "Work item {id:?} [Assigned] to {:?}.",
            coordinator.0
        ))
    }

    fn assign(&self, details: &str) -> Result<String, TeamBoardError> {
        self.require_team()?;
        let (id, rest) = split_word(details);
        let (member, extra) = split_word(rest);
        if id.is_empty() || member.is_empty() || !extra.is_empty() {
            return Err(TeamBoardError::InvalidAssign);
        }

        self.0
            .assign(&WorkItemId(id.into()), &AgentInstanceId(member.into()))?;
        Ok(format!("Work item {id:?} [Assigned] to {member:?}."))
    }

    fn unassign(&self, details: &str) -> Result<String, TeamBoardError> {
        self.require_team()?;
        let (id, rest) = split_word(details);
        if id.is_empty() || !rest.is_empty() {
            return Err(TeamBoardError::InvalidUnassign);
        }

        self.0.unassign(&WorkItemId(id.into()))?;
        Ok(format!("Work item {id:?} [Open]."))
    }

    fn retry(&mut self, details: &str) -> Result<String, TeamBoardError> {
        self.require_team()?;
        let (id, rest) = split_word(details);
        if id.is_empty() || !rest.is_empty() {
            return Err(TeamBoardError::InvalidRetry);
        }

        self.0.retry(&WorkItemId(id.into()))?;
        Ok(format!("Work item {id:?} [Open]."))
    }

    fn finish(
        &mut self,
        details: &str,
        outcome: WorkOutcome,
        member: Option<&str>,
    ) -> Result<String, TeamBoardError> {
        self.require_team()?;
        let (id, note) = split_word(details);
        let actor = match member {
            Some(member) if member.is_empty() || id.is_empty() => {
                return Err(match outcome {
                    WorkOutcome::Completed => TeamBoardError::InvalidCompleteAs,
                    WorkOutcome::Failed => TeamBoardError::InvalidFailAs,
                });
            }
            member => member.map(|member| AgentInstanceId(member.into())),
        };
        let (status, label) = match outcome {
            WorkOutcome::Completed => ("Completed", "result"),
            WorkOutcome::Failed => ("Failed", "reason"),
        };
        self.0
            .finish(WorkItemId(id.into()), outcome, actor.as_ref(), note)?;
        Ok(format!("Work item {id:?} [{status}] ({label}: {note:?})."))
    }

    fn add_member(&self, details: &str) -> Result<String, TeamBoardError> {
        self.require_team()?;
        let (name, rest) = split_word(details);
        if name.is_empty() || !rest.is_empty() {
            return Err(TeamBoardError::InvalidAddMember);
        }

        self.0.add_member(AgentInstanceId(name.into()))?;
        Ok(format!("Manual member {name:?} added."))
    }

    fn send(&self, details: &str) -> Result<String, TeamBoardError> {
        self.require_team()?;
        let (from, rest) = split_word(details);
        let (to, body) = split_word(rest);
        if from.is_empty() || to.is_empty() || body.is_empty() {
            return Err(TeamBoardError::InvalidSend);
        }

        self.0.send(DirectMessage {
            from: AgentInstanceId(from.into()),
            to: AgentInstanceId(to.into()),
            body: body.into(),
        })?;
        Ok(format!("Message queued from {from:?} to {to:?}."))
    }

    fn read_mail(&self, details: &str, action: MailAction) -> Result<String, TeamBoardError> {
        self.require_team()?;
        let (name, rest) = split_word(details);
        if name.is_empty() || !rest.is_empty() {
            return Err(match action {
                MailAction::Receive => TeamBoardError::InvalidReceive,
                MailAction::Peek => TeamBoardError::InvalidPeek,
            });
        }

        let recipient = AgentInstanceId(name.into());
        let message = match action {
            MailAction::Receive => self.0.receive(&recipient)?,
            MailAction::Peek => self.0.peek(&recipient)?,
        };
        Ok(match message {
            Some(message) => format!(
                "Message from {:?} to {:?}: {:?}",
                message.from.0, message.to.0, message.body
            ),
            None => format!("No messages for {name:?}."),
        })
    }

    fn show_item(&self, details: &str) -> Result<String, TeamBoardError> {
        self.require_team()?;
        let (id, rest) = split_word(details);
        if id.is_empty() || !rest.is_empty() {
            return Err(TeamBoardError::InvalidItem);
        }

        let item = self.0.item(&WorkItemId(id.into()))?;
        Ok(format_item(&item))
    }

    fn show_ready(&self, output: &mut impl Write) -> Result<(), TeamBoardError> {
        let ready = self.0.ready()?;
        let mut renderer = TerminalRenderer::new(output);
        if ready.is_empty() {
            renderer.render(TerminalEvent::Result("No ready work items."))?;
        }
        for item in ready {
            renderer.render(TerminalEvent::Result(&format!(
                "{:?}: {:?}",
                item.spec.id.0, item.spec.expected_result
            )))?;
        }
        Ok(())
    }

    /// Renders the manual members and work items in ID order.
    pub(super) fn show(&self, output: &mut impl Write) -> Result<(), TeamBoardError> {
        let team = self.0.snapshot()?;
        let mut renderer = TerminalRenderer::new(output);
        renderer.render(TerminalEvent::Result(&format!(
            "Team goal: {:?} (coordinator: {:?})",
            team.goal, team.coordinator.0
        )))?;
        renderer.render(TerminalEvent::Result(&manual_members(&team.members)))?;
        if team.items.is_empty() {
            renderer.render(TerminalEvent::Result("No work items."))?;
        }
        for item in &team.items {
            renderer.render(TerminalEvent::Result(&format_item(item)))?;
        }
        Ok(())
    }
}

fn format_item(LocalWorkItem { item, finish_note }: &LocalWorkItem) -> String {
    let (status, owner, note_label) = match &item.status {
        WorkStatus::Open => ("Open", None, None),
        WorkStatus::Assigned(owner) => ("Assigned", Some(owner), None),
        WorkStatus::Submitted(owner) => ("Submitted", Some(owner), Some("submission")),
        WorkStatus::Completed(owner) => ("Completed", Some(owner), Some("result")),
        WorkStatus::Failed(owner) => ("Failed", Some(owner), Some("reason")),
    };
    let mut line = format!(
        "{:?} [{status}]: {:?}",
        item.spec.id.0, item.spec.expected_result
    );
    if item.requirement != agentor_runtime::team::WorkRequirement::Manual {
        line.push_str(&format!(" (requirement: {:?})", item.requirement));
    }
    if !item.spec.dependencies.is_empty() {
        let dependencies: Vec<_> = item.spec.dependencies.iter().map(|id| &id.0).collect();
        line.push_str(&format!(" (depends on: {dependencies:?})"));
    }
    if let Some(owner) = owner {
        line.push_str(&format!(" (owner: {:?})", owner.0));
    }
    if let Some((label, note)) = note_label.zip(finish_note.as_deref()) {
        line.push_str(&format!(" ({label}: {note:?})"));
    }
    line
}

fn split_word(input: &str) -> (&str, &str) {
    let (word, rest) = input.split_once(char::is_whitespace).unwrap_or((input, ""));
    (word, rest.trim_start())
}

#[cfg(test)]
mod tests {
    use agentor_runtime::team::TeamError;

    use super::*;

    #[test]
    fn shows_open_items_in_id_order_with_escaped_fields() -> Result<(), TeamBoardError> {
        let mut board = TeamBoard::default();
        board.create("Review\n\u{1b}[2J")?;
        board.add(WorkItemId("z\r".into()), "Verify\toutput")?;
        board.add(WorkItemId("a".into()), "Read \"design\"")?;

        let mut output = Vec::new();
        board.show(&mut output)?;
        assert_eq!(
            output,
            concat!(
                "  Team goal: \"Review\\n\\u{1b}[2J\" (coordinator: \"local\")\n",
                "  Manual members: [\"local\"]. No one is started or woken.\n",
                "  \"a\" [Open]: \"Read \\\"design\\\"\"\n",
                "  \"z\\r\" [Open]: \"Verify\\toutput\"\n",
            )
            .as_bytes()
        );
        Ok(())
    }

    #[test]
    fn item_shows_only_the_matching_board_row_without_changing_it() -> io::Result<()> {
        let mut board = TeamBoard::default();
        let mut output = Vec::new();
        for command in [
            "create Release",
            "add draft Write draft",
            "add-after review --dep draft -- Review \"draft\"",
            "add review-notes Write notes",
            "claim draft",
            "complete draft Ready",
            "claim review",
            "fail review Missing\tapproval",
        ] {
            board.command(command, &mut output)?;
        }

        let mut before = Vec::new();
        board.command("show", &mut before)?;
        for (command, expected) in [
            (
                "item\t review  ",
                "  \"review\" [Failed]: \"Review \\\"draft\\\"\" (depends on: [\"draft\"]) (owner: \"local\") (reason: \"Missing\\tapproval\")\n",
            ),
            (
                "item draft",
                "  \"draft\" [Completed]: \"Write draft\" (owner: \"local\") (result: \"Ready\")\n",
            ),
        ] {
            output.clear();
            board.command(command, &mut output)?;
            assert_eq!(output, expected.as_bytes());
        }
        output.clear();
        board.command("show", &mut output)?;
        assert_eq!(output, before);
        Ok(())
    }

    #[test]
    fn item_rejects_missing_team_bad_arguments_and_unknown_ids() -> io::Result<()> {
        let mut board = TeamBoard::default();
        let mut output = Vec::new();
        board.command("item draft", &mut output)?;
        assert_eq!(output, "Error: no local team has been created\n".as_bytes());
        board.command("create Release", &mut output)?;
        board.command("add draft Write draft", &mut output)?;
        for (command, error) in [
            ("item", "Usage: /team item <id>"),
            ("item draft extra", "Usage: /team item <id>"),
            ("item Draft", "unknown work item \"Draft\""),
            ("item draf", "unknown work item \"draf\""),
        ] {
            output.clear();
            board.command(command, &mut output)?;
            assert_eq!(output, format!("Error: {error}\n").as_bytes());
        }
        Ok(())
    }

    #[test]
    fn rejects_invalid_operations_without_replacing_team_or_item() -> Result<(), TeamBoardError> {
        let mut board = TeamBoard::default();
        let id = WorkItemId("review".into());
        let mut output = Vec::new();
        assert!(matches!(
            board.show(&mut output),
            Err(TeamBoardError::Runtime(LocalTeamError::NoTeam))
        ));
        assert!(output.is_empty());
        assert!(matches!(
            board.add(id.clone(), "Check"),
            Err(TeamBoardError::Runtime(LocalTeamError::NoTeam))
        ));
        assert!(matches!(
            board.create(" \n"),
            Err(TeamBoardError::Runtime(LocalTeamError::EmptyGoal))
        ));
        board.create("First goal")?;
        assert!(matches!(
            board.create("Other goal"),
            Err(TeamBoardError::Runtime(LocalTeamError::AlreadyCreated))
        ));
        assert!(matches!(
            board.add(WorkItemId(" ".into()), "Check"),
            Err(TeamBoardError::Runtime(LocalTeamError::EmptyWorkItemId))
        ));
        assert!(matches!(
            board.add(id.clone(), " \n"),
            Err(TeamBoardError::Runtime(LocalTeamError::EmptyExpectedResult))
        ));
        board.show(&mut output)?;
        assert_eq!(
            output.as_slice(),
            concat!(
                "  Team goal: \"First goal\" (coordinator: \"local\")\n",
                "  Manual members: [\"local\"]. No one is started or woken.\n",
                "  No work items.\n",
            )
            .as_bytes()
        );

        board.add(id.clone(), "First result")?;
        assert!(matches!(
            board.add(id.clone(), "Other result"),
            Err(TeamBoardError::Runtime(LocalTeamError::Team(TeamError::WorkItemExists(duplicate)))) if duplicate == id
        ));
        output.clear();
        board.show(&mut output)?;
        assert_eq!(
            output.as_slice(),
            concat!(
                "  Team goal: \"First goal\" (coordinator: \"local\")\n",
                "  Manual members: [\"local\"]. No one is started or woken.\n",
                "  \"review\" [Open]: \"First result\"\n",
            )
            .as_bytes()
        );
        Ok(())
    }

    #[test]
    fn command_adds_dependencies_in_id_order_and_preserves_descriptions() -> io::Result<()> {
        let mut board = TeamBoard::default();
        let mut output = Vec::new();
        board.command("create Release", &mut output)?;
        board.command("add z keep --dep name -- as text", &mut output)?;
        board.command("add -- Read design", &mut output)?;
        board.command("add a Inspect results", &mut output)?;
        output.clear();
        board.command(
            "add-after report  --dep z\t--dep a --dep -- -- Write  -- final report",
            &mut output,
        )?;
        board.command("show", &mut output)?;
        assert_eq!(
            output,
            concat!(
                "  Work item added.\n",
                "  Team goal: \"Release\" (coordinator: \"local\")\n",
                "  Manual members: [\"local\"]. No one is started or woken.\n",
                "  \"--\" [Open]: \"Read design\"\n",
                "  \"a\" [Open]: \"Inspect results\"\n",
                "  \"report\" [Open]: \"Write  -- final report\" (depends on: [\"--\", \"a\", \"z\"])\n",
                "  \"z\" [Open]: \"keep --dep name -- as text\"\n",
            )
            .as_bytes()
        );
        Ok(())
    }

    #[test]
    fn command_rejects_invalid_dependencies_without_adding_an_item() -> io::Result<()> {
        let mut board = TeamBoard::default();
        let mut output = Vec::new();
        board.command("create Release", &mut output)?;
        board.command("add draft Write draft", &mut output)?;
        for (command, error) in [
            ("add-after report -- Publish", ADD_AFTER_USAGE),
            ("add-after report --dep draft Publish", ADD_AFTER_USAGE),
            (
                "add-after report --dep draft --",
                "the expected result must not be blank",
            ),
            (
                "add-after report --dep draft --dep draft -- Publish",
                "duplicate dependency \"draft\"",
            ),
            (
                "add-after report --dep draft --dep Draft -- Publish",
                "work item \"report\" has unknown dependency \"Draft\"",
            ),
            (
                "add-after report --dep report -- Publish",
                "work item \"report\" has unknown dependency \"report\"",
            ),
        ] {
            output.clear();
            board.command(command, &mut output)?;
            assert_eq!(output, format!("Error: {error}\n").as_bytes(), "{command}");
        }

        output.clear();
        board.command("show", &mut output)?;
        assert_eq!(
            output,
            concat!(
                "  Team goal: \"Release\" (coordinator: \"local\")\n",
                "  Manual members: [\"local\"]. No one is started or woken.\n",
                "  \"draft\" [Open]: \"Write draft\"\n",
            )
            .as_bytes()
        );
        Ok(())
    }

    #[test]
    fn commands_show_assignee_result_and_reason_and_respect_dependency_outcomes() -> io::Result<()>
    {
        let mut board = TeamBoard::default();
        let mut output = Vec::new();
        board.command("create Release", &mut output)?;
        board.command("add draft Write draft", &mut output)?;
        board.command("add-after review --dep draft -- Review draft", &mut output)?;
        board.command(
            "add-after publish --dep review -- Publish draft",
            &mut output,
        )?;

        output.clear();
        board.command("claim review", &mut output)?;
        board.command("claim draft", &mut output)?;
        board.command("show", &mut output)?;
        board.command("complete draft Draft  ready\n\u{1b}[2J", &mut output)?;
        board.command("claim review", &mut output)?;
        board.command("fail review Missing\tapproval", &mut output)?;
        board.command("claim publish", &mut output)?;
        board.command("show", &mut output)?;
        assert_eq!(
            output,
            concat!(
                "Error: work item \"review\" is blocked by \"draft\"\n",
                "  Work item \"draft\" [Assigned] to \"local\".\n",
                "  Team goal: \"Release\" (coordinator: \"local\")\n",
                "  Manual members: [\"local\"]. No one is started or woken.\n",
                "  \"draft\" [Assigned]: \"Write draft\" (owner: \"local\")\n",
                "  \"publish\" [Open]: \"Publish draft\" (depends on: [\"review\"])\n",
                "  \"review\" [Open]: \"Review draft\" (depends on: [\"draft\"])\n",
                "  Work item \"draft\" [Completed] (result: \"Draft  ready\\n\\u{1b}[2J\").\n",
                "  Work item \"review\" [Assigned] to \"local\".\n",
                "  Work item \"review\" [Failed] (reason: \"Missing\\tapproval\").\n",
                "Error: work item \"publish\" is blocked by \"review\"\n",
                "  Team goal: \"Release\" (coordinator: \"local\")\n",
                "  Manual members: [\"local\"]. No one is started or woken.\n",
                "  \"draft\" [Completed]: \"Write draft\" (owner: \"local\") (result: \"Draft  ready\\n\\u{1b}[2J\")\n",
                "  \"publish\" [Open]: \"Publish draft\" (depends on: [\"review\"])\n",
                "  \"review\" [Failed]: \"Review draft\" (depends on: [\"draft\"]) (owner: \"local\") (reason: \"Missing\\tapproval\")\n",
            )
            .as_bytes()
        );
        Ok(())
    }

    #[test]
    fn commands_reject_bad_arguments_and_invalid_transitions() -> io::Result<()> {
        let mut board = TeamBoard::default();
        let mut output = Vec::new();
        board.command("claim draft", &mut output)?;
        board.command("complete draft Ready", &mut output)?;
        board.command("fail draft Missing", &mut output)?;
        assert_eq!(
            output,
            "Error: no local team has been created\n"
                .repeat(3)
                .as_bytes()
        );
        board.command("create Release", &mut output)?;
        board.command("add draft Write draft", &mut output)?;

        for (command, error) in [
            ("claim", "Usage: /team claim <id>"),
            ("claim draft extra", "Usage: /team claim <id>"),
            ("claim Draft", "unknown work item \"Draft\""),
            ("complete", "the work item ID must not be blank"),
            ("complete draft  ", "the result must not be blank"),
            ("fail draft  ", "the failure reason must not be blank"),
            ("fail Draft Missing", "unknown work item \"Draft\""),
            (
                "complete draft Ready",
                "work item \"draft\" is not in the required state",
            ),
        ] {
            output.clear();
            board.command(command, &mut output)?;
            assert_eq!(output, format!("Error: {error}\n").as_bytes(), "{command}");
        }

        output.clear();
        board.command("claim draft", &mut output)?;
        board.command("claim draft", &mut output)?;
        board.command("complete draft Ready", &mut output)?;
        board.command("fail draft Cannot overwrite", &mut output)?;
        board.command("show", &mut output)?;
        assert_eq!(
            output,
            concat!(
                "  Work item \"draft\" [Assigned] to \"local\".\n",
                "Error: work item \"draft\" is not in the required state\n",
                "  Work item \"draft\" [Completed] (result: \"Ready\").\n",
                "Error: work item \"draft\" is not in the required state\n",
                "  Team goal: \"Release\" (coordinator: \"local\")\n",
                "  Manual members: [\"local\"]. No one is started or woken.\n",
                "  \"draft\" [Completed]: \"Write draft\" (owner: \"local\") (result: \"Ready\")\n",
            )
            .as_bytes()
        );
        Ok(())
    }

    #[test]
    fn manual_assignment_and_completion_preserve_ownership_and_dependencies() -> io::Result<()> {
        let mut board = TeamBoard::default();
        let mut output = Vec::new();
        for command in [
            "create Release",
            "add-member writer",
            "add-member reviewer",
            "add draft Write draft",
            "add-after review --dep draft -- Review draft",
            "add-after publish --dep review -- Publish draft",
        ] {
            board.command(command, &mut output)?;
        }

        output.clear();
        for command in [
            "assign review reviewer",
            "assign draft writer",
            "assign draft reviewer",
            "complete draft Ready",
            "fail draft Missing",
            "complete-as reviewer draft Ready",
            "fail-as reviewer draft Missing",
            "complete-as writer draft -- Ready  now\n\u{1b}[2J",
            "complete-as writer draft Cannot overwrite",
            "assign review reviewer",
            "fail-as reviewer review Missing\tapproval",
            "assign publish writer",
            "show",
        ] {
            board.command(command, &mut output)?;
        }
        assert_eq!(
            output,
            concat!(
                "Error: work item \"review\" is blocked by \"draft\"\n",
                "  Work item \"draft\" [Assigned] to \"writer\".\n",
                "Error: work item \"draft\" is not in the required state\n",
                "Error: member \"local\" cannot finish work item \"draft\"\n",
                "Error: member \"local\" cannot finish work item \"draft\"\n",
                "Error: member \"reviewer\" cannot finish work item \"draft\"\n",
                "Error: member \"reviewer\" cannot finish work item \"draft\"\n",
                "  Work item \"draft\" [Completed] (result: \"-- Ready  now\\n\\u{1b}[2J\").\n",
                "Error: work item \"draft\" is not in the required state\n",
                "  Work item \"review\" [Assigned] to \"reviewer\".\n",
                "  Work item \"review\" [Failed] (reason: \"Missing\\tapproval\").\n",
                "Error: work item \"publish\" is blocked by \"review\"\n",
                "  Team goal: \"Release\" (coordinator: \"local\")\n",
                "  Manual members: [\"local\", \"reviewer\", \"writer\"]. No one is started or woken.\n",
                "  \"draft\" [Completed]: \"Write draft\" (owner: \"writer\") (result: \"-- Ready  now\\n\\u{1b}[2J\")\n",
                "  \"publish\" [Open]: \"Publish draft\" (depends on: [\"review\"])\n",
                "  \"review\" [Failed]: \"Review draft\" (depends on: [\"draft\"]) (owner: \"reviewer\") (reason: \"Missing\\tapproval\")\n",
            )
            .as_bytes()
        );
        Ok(())
    }

    #[test]
    fn unassign_returns_item_to_ready_until_reassigned() -> io::Result<()> {
        let mut board = TeamBoard::default();
        let mut output = Vec::new();
        for command in [
            "create Release",
            "add-member writer",
            "add-member reviewer",
            "add draft Write draft",
            "add-after review --dep draft -- Review draft",
            "add-after publish --dep review -- Publish draft",
            "claim draft",
            "complete draft Ready",
            "assign review writer",
        ] {
            board.command(command, &mut output)?;
        }

        output.clear();
        for command in [
            "ready",
            "unassign review",
            "ready",
            "assign review reviewer",
            "ready",
            "show",
        ] {
            board.command(command, &mut output)?;
        }
        assert_eq!(
            output,
            concat!(
                "  No ready work items.\n",
                "  Work item \"review\" [Open].\n",
                "  \"review\": \"Review draft\"\n",
                "  Work item \"review\" [Assigned] to \"reviewer\".\n",
                "  No ready work items.\n",
                "  Team goal: \"Release\" (coordinator: \"local\")\n",
                "  Manual members: [\"local\", \"reviewer\", \"writer\"]. No one is started or woken.\n",
                "  \"draft\" [Completed]: \"Write draft\" (owner: \"local\") (result: \"Ready\")\n",
                "  \"publish\" [Open]: \"Publish draft\" (depends on: [\"review\"])\n",
                "  \"review\" [Assigned]: \"Review draft\" (depends on: [\"draft\"]) (owner: \"reviewer\")\n",
            )
            .as_bytes()
        );
        Ok(())
    }

    #[test]
    fn retry_reopens_failed_item_and_clears_its_reason() -> Result<(), TeamBoardError> {
        let mut board = TeamBoard::default();
        let mut output = Vec::new();
        for command in [
            "retry review",
            "create Release",
            "add review Review draft",
            "add-after publish --dep review -- Publish draft",
            "claim review",
            "fail review Missing approval",
        ] {
            board.command(command, &mut output)?;
        }
        assert!(output.starts_with("Error: no local team has been created\n".as_bytes()));

        for (command, error) in [
            ("retry", "Usage: /team retry <id>"),
            ("retry review extra", "Usage: /team retry <id>"),
            ("retry Review", "unknown work item \"Review\""),
        ] {
            output.clear();
            board.command(command, &mut output)?;
            assert_eq!(output, format!("Error: {error}\n").as_bytes());
        }

        let item = WorkItemId("review".into());
        assert_eq!(
            board.0.item(&item)?.finish_note.as_deref(),
            Some("Missing approval")
        );
        output.clear();
        for command in ["retry review", "ready", "claim publish"] {
            board.command(command, &mut output)?;
        }
        assert_eq!(
            output,
            concat!(
                "  Work item \"review\" [Open].\n",
                "  \"review\": \"Review draft\"\n",
                "Error: work item \"publish\" is blocked by \"review\"\n",
            )
            .as_bytes()
        );
        assert!(board.0.item(&item)?.finish_note.is_none());

        output.clear();
        for command in [
            "claim review",
            "complete review Approved",
            "retry review",
            "claim publish",
        ] {
            board.command(command, &mut output)?;
        }
        assert_eq!(
            output,
            concat!(
                "  Work item \"review\" [Assigned] to \"local\".\n",
                "  Work item \"review\" [Completed] (result: \"Approved\").\n",
                "Error: work item \"review\" is not in the required state\n",
                "  Work item \"publish\" [Assigned] to \"local\".\n",
            )
            .as_bytes()
        );
        assert_eq!(
            board.0.item(&item)?.finish_note.as_deref(),
            Some("Approved")
        );
        Ok(())
    }

    #[test]
    fn manual_assignment_and_completion_reject_invalid_arguments() -> io::Result<()> {
        let mut board = TeamBoard::default();
        let mut output = Vec::new();
        for command in [
            "assign draft writer",
            "unassign draft",
            "complete-as writer draft Ready",
            "fail-as writer draft Missing",
        ] {
            board.command(command, &mut output)?;
        }
        assert_eq!(
            output,
            "Error: no local team has been created\n"
                .repeat(4)
                .as_bytes()
        );
        board.command("create Release", &mut output)?;
        board.command("add-member writer", &mut output)?;
        board.command("add draft Write draft", &mut output)?;
        for (command, error) in [
            ("assign draft", "Usage: /team assign <id> <member>"),
            (
                "assign draft writer extra",
                "Usage: /team assign <id> <member>",
            ),
            ("assign draft Writer", "unknown member \"Writer\""),
            ("assign Draft writer", "unknown work item \"Draft\""),
            ("unassign", "Usage: /team unassign <id>"),
            ("unassign draft writer", "Usage: /team unassign <id>"),
            ("unassign Draft", "unknown work item \"Draft\""),
            (
                "complete-as",
                "Usage: /team complete-as <member> <id> <result>",
            ),
            (
                "fail-as writer",
                "Usage: /team fail-as <member> <id> <reason>",
            ),
        ] {
            output.clear();
            board.command(command, &mut output)?;
            assert_eq!(output, format!("Error: {error}\n").as_bytes(), "{command}");
        }

        board.command("assign draft writer", &mut output)?;
        for (command, error) in [
            (
                "complete-as Writer draft Ready",
                "unknown member \"Writer\"",
            ),
            (
                "complete-as writer Draft Ready",
                "unknown work item \"Draft\"",
            ),
            ("complete-as writer draft", "the result must not be blank"),
            (
                "fail-as writer draft",
                "the failure reason must not be blank",
            ),
        ] {
            output.clear();
            board.command(command, &mut output)?;
            assert_eq!(output, format!("Error: {error}\n").as_bytes(), "{command}");
        }

        output.clear();
        board.command("show", &mut output)?;
        assert_eq!(
            output,
            concat!(
                "  Team goal: \"Release\" (coordinator: \"local\")\n",
                "  Manual members: [\"local\", \"writer\"]. No one is started or woken.\n",
                "  \"draft\" [Assigned]: \"Write draft\" (owner: \"writer\")\n",
            )
            .as_bytes()
        );
        Ok(())
    }

    #[test]
    fn manual_mail_is_escaped_and_received_in_fifo_order_per_member() -> io::Result<()> {
        let mut board = TeamBoard::default();
        let mut output = Vec::new();
        board.command("create Release", &mut output)?;
        output.clear();
        for command in [
            "add-member z\u{1b}",
            "add-member a",
            "show",
            "send local z\u{1b} First  \"draft\"\n\u{1b}[2J",
            "send a z\u{1b} Second\tmessage",
            "send z\u{1b} local Reply",
            "receive a",
            "peek z\u{1b}",
            "receive z\u{1b}",
            "receive local",
            "receive z\u{1b}",
            "receive z\u{1b}",
        ] {
            board.command(command, &mut output)?;
        }
        assert_eq!(
            output,
            concat!(
                "  Manual member \"z\\u{1b}\" added.\n",
                "  Manual member \"a\" added.\n",
                "  Team goal: \"Release\" (coordinator: \"local\")\n",
                "  Manual members: [\"a\", \"local\", \"z\\u{1b}\"]. No one is started or woken.\n",
                "  No work items.\n",
                "  Message queued from \"local\" to \"z\\u{1b}\".\n",
                "  Message queued from \"a\" to \"z\\u{1b}\".\n",
                "  Message queued from \"z\\u{1b}\" to \"local\".\n",
                "  No messages for \"a\".\n",
                "  Message from \"local\" to \"z\\u{1b}\": \"First  \\\"draft\\\"\\n\\u{1b}[2J\"\n",
                "  Message from \"local\" to \"z\\u{1b}\": \"First  \\\"draft\\\"\\n\\u{1b}[2J\"\n",
                "  Message from \"z\\u{1b}\" to \"local\": \"Reply\"\n",
                "  Message from \"a\" to \"z\\u{1b}\": \"Second\\tmessage\"\n",
                "  No messages for \"z\\u{1b}\".\n",
            )
            .as_bytes()
        );
        Ok(())
    }

    #[test]
    fn manual_mail_rejects_invalid_commands_without_changing_pending_messages() -> io::Result<()> {
        let mut board = TeamBoard::default();
        let mut output = Vec::new();
        for command in ["add-member a", "send local a First", "receive a"] {
            board.command(command, &mut output)?;
        }
        assert_eq!(
            output,
            "Error: no local team has been created\n"
                .repeat(3)
                .as_bytes()
        );
        board.command("create Release", &mut output)?;
        board.command("add-member a", &mut output)?;
        board.command("send local a First", &mut output)?;

        for (command, error) in [
            ("add-member", "Usage: /team add-member <name>"),
            ("add-member a b", "Usage: /team add-member <name>"),
            ("add-member local", "member \"local\" already exists"),
            ("add-member a", "member \"a\" already exists"),
            ("send local", "Usage: /team send <from> <to> <message>"),
            ("send local a \t", "Usage: /team send <from> <to> <message>"),
            ("send b\u{1b} a Dropped", "unknown member \"b\\u{1b}\""),
            ("send local A Dropped", "unknown member \"A\""),
            ("receive", "Usage: /team receive <name>"),
            ("receive a extra", "Usage: /team receive <name>"),
            ("receive A", "unknown member \"A\""),
            ("peek", "Usage: /team peek <name>"),
            ("peek a extra", "Usage: /team peek <name>"),
            ("peek A", "unknown member \"A\""),
        ] {
            output.clear();
            board.command(command, &mut output)?;
            assert_eq!(output, format!("Error: {error}\n").as_bytes(), "{command}");
        }

        output.clear();
        board.command("receive a", &mut output)?;
        board.command("receive a", &mut output)?;
        assert_eq!(
            output,
            b"  Message from \"local\" to \"a\": \"First\"\n  No messages for \"a\".\n"
        );
        Ok(())
    }
}
