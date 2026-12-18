use std::io::{self, Write};

use agentor_tui::{TerminalEvent, TerminalRenderer};

const HELP: &str = "Interactive commands:

Sessions
  /sessions           List saved conversations
  /new [name]         Start a new conversation
  /resume <number>    Reopen a conversation
  /fork [name]        Copy this conversation
  /session rename <name>    /session delete <number>

Agent
  /model [provider/alias|default]    /profile [name|default]
  /mode [read-only|read-write|bypass]
  /trust [session]    Show worker access or confirm trust for this conversation
  /context    /goal [outcome]    /goal-complete    /goal-cancel

Activity
  /agents    /tasks    /wait <id>    /stop <id>
  /turn list    /turn show <id>
  /queue [add <text> | remove <id> | edit [id] | clear | pause | resume]
  While working: Enter steer · Ctrl+Q queue · Ctrl+Enter or Ctrl+S interrupt and send · ↑ edit pending
  /turn answer <id>    /turn permission <request-id>    /turn cancel <id>

Esc or Ctrl+C stops the current reply. Ctrl+B sends it to the background.
Enter a task in plain language. Use /exit to leave.
";

pub(super) fn handle(argument: &str, output: &mut impl Write) -> io::Result<()> {
    let event = if argument.trim().is_empty() {
        TerminalEvent::TextDelta(HELP)
    } else {
        TerminalEvent::Error("Usage: /help")
    };
    TerminalRenderer::new(output).render(event)
}
