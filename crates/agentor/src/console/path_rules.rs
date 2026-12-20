//! Manage saved external path rules without changing the current permission mode.

use std::{error::Error, io::Write, path::Path};

use agentor_protocol::{PathAccess, PathRule, PathScope};
use agentor_runtime::permissions::PermissionRequests;
use agentor_tui::{PromptInput, TerminalEvent, TerminalRenderer};

pub(super) fn describe_scope(scope: &PathScope) -> String {
    let kind = if scope.recursive { "tree" } else { "file" };
    format!("{kind} {:?}", scope.path)
}

fn describe(rule: &PathRule) -> String {
    let decision = if rule.allow { "allow" } else { "deny" };
    format!("{decision} {} {}", rule.access, describe_scope(&rule.scope))
}

pub(super) fn handle(
    argument: &str,
    root: &Path,
    input: &mut impl PromptInput,
    output: &mut impl Write,
) -> Result<(), Box<dyn Error>> {
    let rules = PermissionRequests::for_project(root)?;
    let argument = argument.trim_start();
    let (command, rest) = argument
        .split_once(char::is_whitespace)
        .unwrap_or((argument, ""));
    let (verb, rule) = match command {
        "" | "list" if rest.trim().is_empty() => {
            let saved = rules.rules()?;
            let mut renderer = TerminalRenderer::new(output);
            renderer.render(TerminalEvent::Result(&format!(
                "External path rules for {root:?}"
            )))?;
            if saved.is_empty() {
                renderer.render(TerminalEvent::Result("No saved rules."))?;
            }
            for (index, rule) in saved.iter().enumerate() {
                renderer.render(TerminalEvent::Result(&format!(
                    "{}. {}",
                    index + 1,
                    describe(rule)
                )))?;
            }
            renderer.render(TerminalEvent::Result(
                "Trees include all descendants. For an exception, set a more specific rule for the same operation.\n/permissions set <allow|deny> <read|write> <file|tree> <absolute path>\n/permissions remove <number>",
            ))?;
            return Ok(());
        }
        "set" => ("Save", parse_rule(rest)?),
        "remove" => {
            let index = rest
                .trim()
                .parse::<usize>()
                .ok()
                .and_then(|n| n.checked_sub(1))
                .ok_or("Usage: /permissions remove <number>")?;
            let rule = rules
                .rules()?
                .into_iter()
                .nth(index)
                .ok_or("Unknown rule. Check /permissions list.")?;
            ("Remove", rule)
        }
        _ => {
            return Err(
                "Usage: /permissions [list|set|remove]. Use /permissions for details.".into(),
            );
        }
    };
    let prompt = format!(
        "{verb} rule for {root:?}: {}? Trees include all descendants. Type yes to confirm.",
        describe(&rule)
    );
    let message = if !super::confirm(input, output, &prompt)? {
        "No changes."
    } else if command == "set" {
        rules.set_rule(rule)?;
        "Rule saved."
    } else {
        rules.remove_rule(&rule)?;
        "Rule removed."
    };
    TerminalRenderer::new(output).render(TerminalEvent::Result(message))?;
    Ok(())
}

fn parse_rule(argument: &str) -> Result<PathRule, Box<dyn Error>> {
    const USAGE: &str =
        "Usage: /permissions set <allow|deny> <read|write> <file|tree> <absolute path>";
    fn word(s: &str) -> Result<(&str, &str), &'static str> {
        s.trim_start().split_once(char::is_whitespace).ok_or(USAGE)
    }
    let (decision, rest) = word(argument)?;
    let (access, rest) = word(rest)?;
    let (kind, raw_path) = word(rest)?;
    let allow = match decision {
        "allow" => true,
        "deny" => false,
        _ => return Err(USAGE.into()),
    };
    let access = match access {
        "read" => PathAccess::Read,
        "write" => PathAccess::Write,
        _ => return Err(USAGE.into()),
    };
    let recursive = match kind {
        "file" => false,
        "tree" => true,
        _ => return Err(USAGE.into()),
    };
    let path = Path::new(raw_path.trim_start());
    if !path.is_absolute() || argument.contains(['\n', '\r']) {
        return Err(USAGE.into());
    }
    let path = path.canonicalize()?;
    if (recursive && (!path.is_dir() || path.parent().is_none())) || (!recursive && !path.is_file())
    {
        return Err("Choose an existing file or a non-root directory tree.".into());
    }
    Ok(PathRule {
        access,
        scope: PathScope { path, recursive },
        allow,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rules_and_exceptions_keep_operation_and_exact_path() -> Result<(), Box<dyn Error>> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("private notes.txt");
        std::fs::write(&file, "")?;
        let tree = parse_rule(&format!("allow read tree {}", dir.path().display()))?;
        assert!(tree.allow && tree.scope.recursive);
        assert_eq!(tree.access, PathAccess::Read);
        assert_eq!(tree.scope.path, dir.path().canonicalize()?);
        let exception = parse_rule(&format!("deny read file {}", file.display()))?;
        assert!(!exception.allow && !exception.scope.recursive);
        assert_eq!(exception.scope.path, file.canonicalize()?);
        let write = parse_rule(&format!("allow write file {}", file.display()))?;
        assert_eq!(write.scope, exception.scope);
        assert_eq!(write.access, PathAccess::Write);
        assert!(parse_rule(&format!("allow read tree {}", file.display())).is_err());
        assert!(parse_rule("allow read file relative").is_err());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn confirmation_shows_link_target_not_alias() -> Result<(), Box<dyn Error>> {
        let dir = tempfile::tempdir()?;
        let alias = dir.path().join("alias");
        std::os::unix::fs::symlink(dir.path(), &alias)?;
        let rule = parse_rule(&format!("allow read tree {}", alias.display()))?;
        assert!(describe(&rule).contains(&format!("{:?}", dir.path().canonicalize()?)));
        assert!(parse_rule("allow read tree /").is_err());
        Ok(())
    }
}
