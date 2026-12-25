use std::io::{self, Write};

use agentor_tui::{TerminalEvent, TerminalRenderer};

fn help() -> String {
    let usage = |name: &str| {
        super::catalog::COMMANDS
            .iter()
            .find(|spec| spec.name == name)
            .map_or_else(|| name.to_owned(), super::catalog::Spec::usage)
    };
    format!(
        "Interactive commands:

Sessions
  /sessions           List saved conversations
  {:18}  Start a new conversation
  {:18}  Reopen a conversation
  {:18}  Copy this conversation
  /session rename <name>    /session delete <number>

Agent
  {}    {}
  {}    Show or change reasoning effort; default resets the override
  {}
  {}    Show trust or grant it for a session or project
  {}
  {}
  /context    {}    /goal-complete    /goal-cancel

Activity
  /agents    /tasks    {}    {}
  /turn list    /turn show <id>
  /queue [add <text> | remove <id> | edit [id] | clear | pause | resume]
  /next <task>    /now <message>    /cancel
  /next-model [use|keep|cancel]    Decide on a model offered for one message
  /default-model [provider/id|reset|undo|save|keep]    Model of new conversations in this project
  /question [skip]    /turn permission <request-id>    /turn cancel <id>

While working, Enter adds guidance. /new and /resume keep other tasks running.
Enter a task in plain language. Use /exit to leave.
",
        usage("/new"),
        usage("/resume"),
        usage("/fork"),
        usage("/model"),
        usage("/profile"),
        usage("/effort"),
        usage("/mode"),
        usage("/trust"),
        usage("/permissions"),
        usage("/mcp"),
        usage("/goal"),
        usage("/wait"),
        usage("/stop"),
    )
}

pub(super) fn handle(argument: &str, output: &mut impl Write) -> io::Result<()> {
    let text;
    let event = if argument.trim().is_empty() {
        text = help();
        TerminalEvent::TextDelta(&text)
    } else {
        TerminalEvent::Error("Usage: /help")
    };
    TerminalRenderer::new(output).render(event)
}
