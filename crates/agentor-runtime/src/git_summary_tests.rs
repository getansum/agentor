use std::{io, process::Command};

use agentor_git::GitOperation;

use super::*;

#[test]
fn requires_trust_before_discovery() {
    for trust in [WorkspaceTrust::Undecided, WorkspaceTrust::Untrusted] {
        let result = summarize(Path::new("\0"), trust);
        assert!(
            matches!(result, Err(GitSummaryError::TrustRequired { trust: actual }) if actual == trust)
        );
        let result = list_worktrees(Path::new("\0"), trust);
        assert!(matches!(
            result,
            Err(GitSummaryError::WorktreeListTrustRequired { trust: actual }) if actual == trust
        ));
    }
}

#[test]
fn git_diagnostic_quotes_directory_and_discards_raw_stderr() -> io::Result<()> {
    let status = Command::new("git").arg("--version").output()?.status;
    for operation in [GitOperation::Status, GitOperation::ListWorktrees] {
        let error = GitSummaryError::from(GitError::Failed {
            operation,
            directory: PathBuf::from("directory\n\x1b[31m"),
            exit_status: status,
            stderr: "\x1b[31m\nprivate contents".into(),
        });
        let diagnostic = error.to_string();
        assert!(diagnostic.contains("\"directory\\n\\u{1b}[31m\""));
        assert!(!diagnostic.contains(['\n', '\x1b']));
        assert!(!diagnostic.contains("private contents"));
    }
    Ok(())
}
