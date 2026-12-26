//! Slash command grammar shared by interactive completion and compact help.
use agentor_protocol::{CommandName, ReasoningEffort};

#[derive(Clone, Copy)]
pub(super) enum Source {
    Text,
    Choices(&'static [Spec]),
    Models,
    Efforts,
    Profiles,
    Sessions,
    /// Messages of this conversation, by the position of their last record.
    Messages,
    Queue,
    Tasks,
    Agents,
    Turns,
}
use Source::*;

pub(super) struct Spec {
    pub name: &'static str,
    pub args: &'static str,
    pub description: &'static str,
    pub source: Source,
}

impl Spec {
    pub fn usage(&self) -> String {
        format!("{} {}", self.name, self.args).trim_end().into()
    }

    pub fn during_turn(&self, argument: &str) -> Availability {
        use Availability::*;
        match self.name {
            "/model" | "/effort" | "/profile" | "/goal" | "/mode" | "/trust"
                if argument.is_empty() =>
            {
                Now
            }
            "/trust" if argument == "status" => Now,
            "/session"
                if matches!(
                    argument.split_whitespace().next(),
                    Some("model" | "profile" | "fork")
                ) =>
            {
                Idle
            }
            "/new" | "/resume" | "/session" | "/sessions" | "/question" | "/queue" | "/next"
            | "/cancel" | "/now" | "/next-model" | "/default-model" | "/help" | "/context"
            | "/tasks" | "/agents" | "/turn" | "/stop" | "/exit" => Now,
            "/model" | "/effort" | "/profile" | "/goal" => Choose,
            _ => Idle,
        }
    }
}

#[derive(PartialEq, Eq)]
pub(super) enum Availability {
    Now,
    Choose,
    Idle,
}

pub(super) enum Change {
    Model(String),
    Effort(Option<ReasoningEffort>),
    Profile(String),
    Goal(String),
}

impl Change {
    pub fn parse(
        command: &str,
        value: &str,
        sessions: Option<&agentor_runtime::interactive::InteractiveSessions>,
    ) -> Result<Self, String> {
        match command {
            "/model"
                if sessions
                    .is_some_and(|s| value == "default" || s.models().any(|m| m == value)) =>
            {
                Ok(Self::Model(value.into()))
            }
            "/profile"
                if sessions
                    .is_some_and(|s| value == "default" || s.profiles().any(|p| p == value)) =>
            {
                Ok(Self::Profile(value.into()))
            }
            "/effort" => {
                let manager = sessions.ok_or("Reasoning effort requires a configured session.")?;
                Ok(Self::Effort(parse_effort(
                    value,
                    &manager.current_reasoning_efforts(),
                )?))
            }
            "/goal" => Ok(Self::Goal(value.into())),
            _ => Err("Unknown selection. Choose a configured value.".into()),
        }
    }
    pub fn line(&self) -> String {
        match self {
            Self::Model(v) => format!("/model {v}"),
            Self::Effort(v) => format!("/effort {}", effort_name(*v)),
            Self::Profile(v) => format!("/profile {v}"),
            Self::Goal(v) => format!("/goal {v}"),
        }
    }
}

pub(super) fn effort_name(effort: Option<ReasoningEffort>) -> &'static str {
    effort.map_or("default", ReasoningEffort::as_str)
}

pub(super) fn format_efforts(supported: &[ReasoningEffort]) -> String {
    std::iter::once("default")
        .chain(supported.iter().copied().map(ReasoningEffort::as_str))
        .collect::<Vec<_>>()
        .join(" ")
}

pub(super) fn parse_effort(
    value: &str,
    supported: &[ReasoningEffort],
) -> Result<Option<ReasoningEffort>, String> {
    if value == "default" {
        return Ok(None);
    }
    let available = || format_efforts(supported);
    let effort = value.parse::<ReasoningEffort>().map_err(|_| {
        format!(
            "Unknown reasoning effort '{value}'. Available: {}",
            available()
        )
    })?;
    if !supported.contains(&effort) {
        return Err(format!(
            "Reasoning effort '{effort}' is not supported by this model. Available: {}",
            available()
        ));
    }
    Ok(Some(effort))
}

pub(super) fn is_command(line: &str) -> bool {
    line.split_whitespace()
        .next()
        .and_then(|name| name.strip_prefix('/'))
        .is_some_and(|name| {
            !name.is_empty()
                && name
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || ch == '-')
        })
}

const fn spec(
    name: &'static str,
    args: &'static str,
    description: &'static str,
    source: Source,
) -> Spec {
    Spec {
        name,
        args,
        description,
        source,
    }
}
const fn action(name: &'static str, description: &'static str) -> Spec {
    spec(name, "", description, Text)
}

pub(super) static COMMANDS: &[Spec] = &[
    spec(
        "/connect",
        "[provider]",
        "Connect a model provider",
        Choices(&[
            action("openai", "ChatGPT or API key"),
            action("opencodex", "Your opencodex server"),
            action("openai-compatible", "Custom endpoint"),
        ]),
    ),
    spec(
        "/disconnect",
        "<provider> [account]",
        "Sign out of a saved account",
        Text,
    ),
    action("/providers", "List model connections"),
    spec(
        "/attach",
        "PATH",
        "Attach an image to the next message",
        Text,
    ),
    action("/paste", "Attach clipboard image · Ctrl+V"),
    action("/images", "List pending images"),
    spec(
        "/detach",
        "[NUMBER|all]",
        "Remove last or selected image",
        Text,
    ),
    spec(
        "/mcp",
        "[list|connect|disconnect|reconnect|enable|disable|tools|auth|logout|allow|deny] [server] [tool]",
        "Manage MCP servers and session tool permissions",
        Text,
    ),
    spec("/models", "[provider/id]", "List or choose models", Models),
    spec(
        "/model",
        "[provider/id|default|info|refresh]",
        "Show or change the model",
        Models,
    ),
    spec(
        "/default-model",
        "[provider/id|reset|undo|save|keep]",
        "Show or change the model of new conversations in this project",
        Models,
    ),
    spec(
        "/effort",
        "[level|default]",
        "Show or change reasoning effort for this model",
        Efforts,
    ),
    spec(
        "/mode",
        "[read-only|read-write|bypass]",
        "Show or change permission mode",
        Choices(&[
            action("read-only", "Read without changing files"),
            action("read-write", "Allow workspace changes"),
            action("bypass", "Skip permission prompts"),
        ]),
    ),
    spec(
        "/permissions",
        "[list | set <allow|deny> <read|write> <file|tree> <absolute path> | remove <number>]",
        "Manage saved external path rules for this project",
        Choices(&[
            action("list", "List saved rules"),
            action("set", "Add or replace a rule or a more specific exception"),
            action("remove", "Remove a rule by number"),
        ]),
    ),
    spec(
        "/trust",
        "[status|session|workspace]",
        "Show or confirm workspace trust",
        Choices(&[
            action("status", "Show workspace trust and worker access"),
            action(
                "workspace",
                "Remember trust for this project across launches · requires confirmation",
            ),
            action(
                "session",
                "Trust this conversation until exit · requires confirmation",
            ),
        ]),
    ),
    action("/context", "Show context and token usage"),
    action("/skills", "List available skills"),
    spec("/skill", "<id> [arguments]", "Activate a skill", Text),
    spec(
        "/goal",
        "[outcome]",
        "Show or update the current goal",
        Text,
    ),
    action("/agents", "Show team members"),
    action("/tasks", "Show background tasks"),
    spec("/next", "<message>", "Queue a separate task", Text),
    spec(
        "/next-model",
        "[use|keep|cancel]",
        "Decide on a model offered for one message",
        Choices(&[
            action("use", "Use the offered model for the next message"),
            action("keep", "Keep the current model"),
            action("cancel", "Cancel an accepted model"),
        ]),
    ),
    action("/cancel", "Stop the current task"),
    spec(
        "/now",
        "<message>",
        "Stop the current task and send immediately",
        Text,
    ),
    spec(
        "/question",
        "[skip]",
        "View and answer pending questions",
        Choices(&[action("skip", "Select a question to skip")]),
    ),
    action("/sessions", "List conversations"),
    spec("/resume", "<number>", "Reopen a conversation", Sessions),
    spec("/new", "[name]", "Start a conversation", Text),
    spec(
        "/fork",
        "[name|message]",
        "Copy this conversation, whole or up to a message",
        Messages,
    ),
    spec(
        "/profile",
        "[name|default]",
        "Show or switch agent profile",
        Profiles,
    ),
    spec(
        "/session",
        "[action]",
        "Manage conversations",
        Choices(&[
            action("list", "List conversations"),
            spec("new", "[name]", "Start a conversation", Text),
            spec(
                "fork",
                "[name|message]",
                "Copy this conversation, whole or up to a message",
                Messages,
            ),
            spec("switch", "<number>", "Reopen a conversation", Sessions),
            spec("rename", "<name>", "Rename this conversation", Text),
            spec(
                "delete",
                "<number>",
                "Delete a conversation · requires confirmation",
                Sessions,
            ),
        ]),
    ),
    spec(
        "/queue",
        "[action]",
        "Manage queued messages",
        Choices(&[
            action("list", "Show pending messages"),
            spec("add", "<text>", "Queue a separate task", Text),
            spec("edit", "[id]", "Return a message to the editor", Queue),
            spec("remove", "<id>", "Remove a queued message", Queue),
            action("clear", "Remove all pending messages"),
            action("pause", "Pause automatic delivery"),
            action("resume", "Resume delivery"),
        ]),
    ),
    spec(
        "/turn",
        "[action]",
        "Manage background turns",
        Choices(&[
            action("list", "List background turns"),
            spec("start", "<prompt>", "Start a background turn", Text),
            spec("show", "<id>", "Show turn result", Turns),
            spec(
                "permission",
                "<request-id>",
                "Review a permission request",
                Turns,
            ),
            spec("cancel", "<id>", "Cancel a turn", Turns),
        ]),
    ),
    spec("/wait", "<id>", "Wait for a task", Tasks),
    spec(
        "/stop",
        "<id>|wake",
        "Stop a task or cancel automatic continuation",
        Tasks,
    ),
    spec("/wait-any", "<id> [id ...]", "Wait for any task", Tasks),
    spec("/wait-all", "<id> [id ...]", "Wait for all tasks", Tasks),
    action("/goal-complete", "Mark the goal complete"),
    action("/goal-cancel", "Cancel the goal"),
    action("/help", "Show interactive commands"),
    action("/exit", "Leave Agentor"),
    spec(
        "/agent",
        "[action]",
        "Manage background agents",
        Choices(&[
            action("list", "Show open agents"),
            spec(
                "open",
                "<id> [profile] [--identity <name>]",
                "Open an agent",
                Text,
            ),
            spec("start", "<id> <prompt>", "Send a task", Agents),
            spec("status", "<id>", "Inspect an agent", Agents),
            spec("resume", "<id>", "Resume an agent", Agents),
            spec("cancel", "<id>", "Cancel agent work", Agents),
            spec("close", "<id>", "Close an agent", Agents),
        ]),
    ),
    spec(
        "/team",
        "[action]",
        "Manage the team board",
        Choices(&[
            action("show", "Show board"),
            action("ready", "Show ready items"),
            spec("create", "<goal>", "Create a team", Text),
            spec("item", "<id>", "Inspect an item", Text),
            spec("add", "<id> <result>", "Add an item", Text),
            spec(
                "add-after",
                "<id> --dep <id> ... -- <result>",
                "Add a dependent item",
                Text,
            ),
            spec("claim", "<id>", "Claim an item", Text),
            spec("assign", "<id> <member>", "Assign an item", Text),
            spec("unassign", "<id>", "Remove assignment", Text),
            spec("complete", "<id> <result>", "Complete an item", Text),
            spec("fail", "<id> <reason>", "Record failure", Text),
            spec("retry", "<id>", "Retry an item", Text),
            spec(
                "complete-as",
                "<member> <id> <result>",
                "Complete for a member",
                Text,
            ),
            spec(
                "fail-as",
                "<member> <id> <reason>",
                "Record member failure",
                Text,
            ),
            spec("add-member", "<name>", "Add a member", Text),
            spec("send", "<from> <to> <message>", "Send a message", Text),
            spec("receive", "<name>", "Read inbox", Text),
            spec("peek", "<name>", "Preview inbox", Text),
        ]),
    ),
    spec("/workflow-check", "<path>", "Validate a workflow", Text),
    spec(
        "/workflow-run",
        "[action]",
        "Manage a workflow run",
        Choices(&[
            spec("open", "<path>", "Open a workflow", Text),
            action("show", "Show run"),
            action("ready", "Show ready steps"),
            spec("step", "<id>", "Inspect a step", Text),
            spec("start", "<id>", "Start a step", Text),
            spec("success", "<id> <result>", "Record success", Text),
            spec("failure", "<id> <reason>", "Record failure", Text),
            spec(
                "close",
                "[--discard]",
                "Close run",
                Choices(&[action("--discard", "Discard changes")]),
            ),
            spec("save", "<path>", "Save run", Text),
            spec("load", "<path>", "Load run", Text),
        ]),
    ),
    spec("/memory", "[query]", "Search memory", Text),
    spec(
        "/memory-auto",
        "[on|off]",
        "Automatic memory capture",
        Choices(&[
            action("on", "Enable capture"),
            action("off", "Disable capture"),
        ]),
    ),
    spec("/memory-add", "<id> <text>", "Add a memory", Text),
    spec("/memory-edit", "<id> <text>", "Edit a memory", Text),
    spec("/memory-delete", "<id>", "Delete a memory", Text),
    spec(
        "/memory-consolidate",
        "<keep-id> <retire-id>",
        "Merge memories",
        Text,
    ),
    spec(
        CommandName::Compact.name(),
        "[<turns> <summary>]",
        CommandName::Compact.description(),
        Text,
    ),
    action(
        CommandName::RefreshModels.name(),
        CommandName::RefreshModels.description(),
    ),
    action("/compact-clear", "Remove summary"),
    spec("/compact-generate", "<turns>", "Generate a summary", Text),
    spec(
        "/compact-start",
        "<turns>",
        "Start background summary",
        Text,
    ),
    action("/compact-status", "Show summary progress"),
    spec("/compact-install", "<id>", "Apply generated summary", Text),
    spec("/compact-cancel", "<id>", "Cancel summary", Text),
    spec("/compact-wait", "<id>", "Wait for summary", Text),
    spec("/ask-start", "<prompt>", "Start a background prompt", Text),
    action("/ask-status", "Show prompt status"),
    spec("/ask-cancel", "<id>", "Cancel background prompt", Text),
    spec("/ask-wait", "<id>", "Wait for background prompt", Text),
    spec(
        "/tool-output",
        "<call-id> [byte-offset]",
        "Read recorded tool output",
        Text,
    ),
];
