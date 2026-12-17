use super::*;

fn absolute(path: &str) -> PathBuf {
    if cfg!(windows) {
        PathBuf::from(format!("C:/{path}"))
    } else {
        PathBuf::from(format!("/{path}"))
    }
}

fn exec(
    directory: &str,
    program: &str,
    args: &[&str],
) -> Result<CommandInvocation, CommandInvocationError> {
    CommandInvocation::exec(
        absolute(directory),
        absolute(program),
        args.iter().map(OsString::from).collect(),
    )
}

fn shell(
    directory: &str,
    executable: &str,
    script: &str,
) -> Result<CommandInvocation, CommandInvocationError> {
    CommandInvocation::shell(absolute(directory), absolute(executable), script.into())
}

#[test]
fn exec_matches_only_the_same_program_ordered_arguments_and_directory()
-> Result<(), CommandInvocationError> {
    let approved = exec("project", "bin/tool", &["one two", "*"])?;
    let rule = CommandAllowRule::new(approved);
    assert_eq!(
        rule.check(&exec("project", "bin/tool", &["one two", "*"])?),
        CommandRule::MatchedAllowRule
    );

    for actual in [
        exec("project", "bin/tool", &["one", "two", "*"])?,
        exec("project", "bin/tool", &["*", "one two"])?,
        exec("project", "bin/tool", &["one two", "file"])?,
        exec("project", "bin/tool", &["one two", "*", ""])?,
        exec("project", "bin/tool-extra", &["one two", "*"])?,
        exec("project", "bin/./tool", &["one two", "*"])?,
        exec("project/subdir", "bin/tool", &["one two", "*"])?,
        exec("project/.", "bin/tool", &["one two", "*"])?,
        exec("Project", "bin/tool", &["one two", "*"])?,
    ] {
        assert_eq!(rule.check(&actual), CommandRule::NoAllowRule, "{actual:?}");
    }
    Ok(())
}

#[test]
fn shell_matches_only_the_same_shell_full_script_and_directory()
-> Result<(), CommandInvocationError> {
    let script = "echo *\necho done";
    let approved = shell("project", "bin/shell", script)?;
    let rule = CommandAllowRule::new(approved);
    assert_eq!(
        rule.check(&shell("project", "bin/shell", script)?),
        CommandRule::MatchedAllowRule
    );

    for actual in [
        shell("project", "bin/shell", "echo *")?,
        shell("project", "bin/shell", "echo *\necho done; echo extra")?,
        shell("project", "bin/shell", "echo file\necho done")?,
        shell("project", "bin/shell", "echo *\r\necho done")?,
        shell("project", "bin/shell", "echo  *\necho done")?,
        shell("project", "bin/other-shell", script)?,
        shell("project/", "bin/shell", script)?,
    ] {
        assert_eq!(rule.check(&actual), CommandRule::NoAllowRule, "{actual:?}");
    }
    Ok(())
}

#[test]
fn exec_and_shell_rules_never_authorize_each_other() -> Result<(), CommandInvocationError> {
    let exec = exec("project", "bin/shell", &["echo test"])?;
    let shell = shell("project", "bin/shell", "echo test")?;
    let exec_rule = CommandAllowRule::new(exec.clone());
    let shell_rule = CommandAllowRule::new(shell.clone());
    let policy = PermissionPolicy::new(
        PermissionMode::ReadWrite,
        DeletionPolicy::Deny,
        WorkspaceTrust::Trusted,
    );

    for (rule, other) in [(&exec_rule, &shell), (&shell_rule, &exec)] {
        assert_eq!(rule.check(other), CommandRule::NoAllowRule);
        assert_eq!(
            policy.evaluate(PermissionAction::RunLocalCommand(rule.check(other))),
            PermissionDecision::RequireConfirmation(ConfirmationReason::LocalCommand)
        );
    }
    assert_eq!(
        policy.evaluate(PermissionAction::RunLocalCommand(exec_rule.check(&exec))),
        PermissionDecision::Allow
    );
    Ok(())
}

#[test]
#[cfg(any(unix, windows))]
fn native_arguments_are_compared_without_lossy_unicode_conversion()
-> Result<(), CommandInvocationError> {
    #[cfg(unix)]
    let [first, second] = {
        use std::os::unix::ffi::OsStringExt;
        [
            OsString::from_vec(vec![0xfe]),
            OsString::from_vec(vec![0xff]),
        ]
    };
    #[cfg(windows)]
    let [first, second] = {
        use std::os::windows::ffi::OsStringExt;
        [
            OsString::from_wide(&[0xd800]),
            OsString::from_wide(&[0xd801]),
        ]
    };

    let approved = CommandInvocation::exec(absolute("project"), absolute("bin/tool"), vec![first])?;
    let actual = CommandInvocation::exec(absolute("project"), absolute("bin/tool"), vec![second])?;
    let rule = CommandAllowRule::new(approved);
    assert_eq!(rule.check(&actual), CommandRule::NoAllowRule);
    Ok(())
}

#[test]
fn unresolved_directory_program_and_shell_are_rejected() {
    use CommandInvocationError::*;

    assert_eq!(
        CommandInvocation::exec("project".into(), absolute("bin/tool"), vec![]),
        Err(WorkingDirectoryNotAbsolute)
    );
    assert_eq!(
        CommandInvocation::exec(absolute("project"), "tool".into(), vec![]),
        Err(ExecutableNotAbsolute)
    );
    assert_eq!(
        CommandInvocation::shell("project".into(), absolute("bin/shell"), "echo test".into()),
        Err(WorkingDirectoryNotAbsolute)
    );
    assert_eq!(
        CommandInvocation::shell(absolute("project"), "shell".into(), "echo test".into()),
        Err(ExecutableNotAbsolute)
    );
}
