//! Shared grammar for operator commands, which are not conversation messages.
use std::num::NonZeroUsize;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommandName {
    RefreshModels,
    Compact,
    Trust,
}

impl CommandName {
    pub const ALL: [Self; 3] = [Self::RefreshModels, Self::Compact, Self::Trust];

    pub const fn name(self) -> &'static str {
        match self {
            Self::RefreshModels => "/models-reload",
            Self::Compact => "/compact",
            Self::Trust => "/trust",
        }
    }

    pub const fn description(self) -> &'static str {
        match self {
            Self::RefreshModels => "Refresh the model list",
            Self::Compact => "Compact this session’s context",
            Self::Trust => "Check trust or grant it with session or workspace",
        }
    }

    pub fn suggestions(text: &str) -> impl Iterator<Item = Self> + '_ {
        let prefix = text.trim();
        Self::ALL
            .into_iter()
            .filter(move |name| prefix.starts_with('/') && name.name().starts_with(prefix))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrustScope {
    Session,
    Workspace,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrustCommand {
    Status,
    Grant(TrustScope),
}

impl TrustCommand {
    pub fn parse(args: &str) -> Result<Self, &'static str> {
        match args.trim() {
            "" | "status" => Ok(Self::Status),
            "session" => Ok(Self::Grant(TrustScope::Session)),
            "workspace" => Ok(Self::Grant(TrustScope::Workspace)),
            _ => Err("Usage: /trust [status|session|workspace]"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OperatorCommand {
    RefreshModels,
    Compact,
    InstallSummary {
        turns: NonZeroUsize,
        summary: String,
    },
    Trust(TrustCommand),
}

impl OperatorCommand {
    pub fn name(&self) -> CommandName {
        match self {
            Self::RefreshModels => CommandName::RefreshModels,
            Self::Compact | Self::InstallSummary { .. } => CommandName::Compact,
            Self::Trust(_) => CommandName::Trust,
        }
    }

    /// `None` means this is not an operator command from this catalog.
    pub fn parse(line: &str) -> Option<Result<Self, &'static str>> {
        let line = line.trim_start();
        let (name, args) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
        match name {
            name if name == CommandName::RefreshModels.name() || name == "/refresh-models" => {
                Some(if args.trim().is_empty() {
                    Ok(Self::RefreshModels)
                } else {
                    Err("Usage: /models-reload")
                })
            }
            "/model" | "/models" if args.trim() == "refresh" => Some(Ok(Self::RefreshModels)),
            name if name == CommandName::Compact.name() => Some(if args.trim().is_empty() {
                Ok(Self::Compact)
            } else {
                Self::parse_summary(args).map(|(turns, summary)| Self::InstallSummary {
                    turns,
                    summary: summary.into(),
                })
            }),
            name if name == CommandName::Trust.name() => {
                Some(TrustCommand::parse(args).map(Self::Trust))
            }
            _ => None,
        }
    }

    fn parse_summary(args: &str) -> Result<(NonZeroUsize, &str), &'static str> {
        const USAGE: &str = "Usage: /compact [<positive turn count> <summary>]";
        if args.len() > 16 * 1024 {
            return Err("Compaction arguments must not exceed 16 KiB.");
        }
        if args
            .chars()
            .any(|ch| (ch.is_control() && ch != '\t') || matches!(ch, '\u{2028}' | '\u{2029}'))
        {
            return Err("Compaction requires a single line of text without control characters.");
        }
        let (count, summary) = args
            .trim_start()
            .split_once(char::is_whitespace)
            .ok_or(USAGE)?;
        let summary = summary.trim_start();
        if summary.is_empty() || !count.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(USAGE);
        }
        Ok((count.parse().map_err(|_| USAGE)?, summary))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_trust_scopes_and_suggests_command() {
        assert_eq!(
            CommandName::suggestions("/tr").next(),
            Some(CommandName::Trust)
        );
        for (line, command) in [
            ("/trust", TrustCommand::Status),
            ("/trust status", TrustCommand::Status),
            ("/trust session", TrustCommand::Grant(TrustScope::Session)),
            (
                "/trust workspace",
                TrustCommand::Grant(TrustScope::Workspace),
            ),
        ] {
            assert_eq!(
                OperatorCommand::parse(line),
                Some(Ok(OperatorCommand::Trust(command)))
            );
        }
        assert!(matches!(
            OperatorCommand::parse("/trust workspace extra"),
            Some(Err(_))
        ));
        assert!(OperatorCommand::parse("/trustworthy").is_none());
    }

    #[test]
    fn parses_shared_commands_and_legacy_forms() {
        assert_eq!(
            CommandName::suggestions("/mod").next().unwrap().name(),
            "/models-reload"
        );
        assert_eq!(
            CommandName::suggestions("/com").next().unwrap().name(),
            "/compact"
        );
        assert_eq!(
            OperatorCommand::parse("/models-reload"),
            Some(Ok(OperatorCommand::RefreshModels))
        );
        assert_eq!(
            OperatorCommand::parse(" /model refresh "),
            Some(Ok(OperatorCommand::RefreshModels))
        );
        assert_eq!(
            OperatorCommand::parse("/refresh-models"),
            Some(Ok(OperatorCommand::RefreshModels))
        );
        assert_eq!(
            OperatorCommand::parse("/compact "),
            Some(Ok(OperatorCommand::Compact))
        );
        assert!(
            matches!(OperatorCommand::parse("/compact 2  Сводка  \t "), Some(Ok(OperatorCommand::InstallSummary { turns, summary })) if turns.get() == 2 && summary == "Сводка  \t ")
        );
        for malformed in [
            "/compact 1",
            "/compact 0 text",
            "/compact +1 text",
            "/compact 1 text\nmore",
            "/compact 1 text\0",
            "/refresh-models extra",
        ] {
            assert!(
                matches!(OperatorCommand::parse(malformed), Some(Err(_))),
                "{malformed:?}"
            );
        }
        assert!(
            OperatorCommand::parse(&format!("/compact 1 {}", "x".repeat(16 * 1024)))
                .unwrap()
                .is_err()
        );
        assert!(OperatorCommand::parse("/skill example").is_none());
    }
}
