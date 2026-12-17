use std::fs;

use super::*;
use crate::local_toml::MAX_BYTES;

const WORKFLOW: &str = r#"
[workflow]
name = "private workflow name"
[[steps]]
id = "base"
agent = "private agent"
prompt = "private prompt"
[[steps]]
id = "first"
agent = "private agent"
depends_on = ["base"]
prompt = "private prompt"
[[steps]]
id = 'second\step'
agent = "private agent"
prompt = "private prompt"
[[steps]]
id = 'finish"step'
agent = "private agent"
depends_on = ['second\step', "first"]
prompt = "private prompt"
"#;

#[test]
fn reports_escaped_id_and_only_direct_dependencies_in_list_order()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("workflow.toml");
    fs::write(&path, WORKFLOW)?;

    let summary = inspect_step(&path, "finish\"step")?;
    assert_eq!(summary.id.as_str(), "finish\"step");
    assert_eq!(
        summary.to_string(),
        "Step: \"finish\\\"step\"\nDirect dependencies: [\"second\\\\step\", \"first\"]"
    );
    assert!(!format!("{summary:?}").contains("private"));
    assert_eq!(
        inspect_step(&path, "base")?.to_string(),
        "Step: \"base\"\nDirect dependencies: []"
    );
    Ok(())
}

#[test]
fn reports_a_missing_exact_id_with_escaped_display() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("workflow.toml");
    fs::write(&path, WORKFLOW)?;

    let Err(error @ WorkflowStepError::NotFound { .. }) = inspect_step(&path, "Finish\"step")
    else {
        panic!("expected the differing case to give a missing step");
    };
    assert_eq!(
        error.to_string(),
        format!("step \"Finish\\\"step\" not found in workflow file {path:?}")
    );
    Ok(())
}

#[test]
fn rejects_invalid_ids_without_opening_the_file() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("absent.toml");
    for id in ["", " first", "first\n\x1b"] {
        let Err(error @ WorkflowStepError::InvalidId(_)) = inspect_step(&path, id) else {
            panic!("expected an invalid ID for {id:?}");
        };
        assert!(error.to_string().ends_with(&format!("{id:?}")));
    }
    Ok(())
}

#[test]
fn validates_the_entire_workflow_before_returning_a_step() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("invalid.toml");
    let invalid = WORKFLOW.replace(
        "depends_on = [\"base\"]",
        "depends_on = [\"private-missing\"]",
    );
    fs::write(&path, invalid)?;

    let Err(error @ WorkflowStepError::Check(WorkflowCheckError::InvalidGraph { .. })) =
        inspect_step(&path, "base")
    else {
        panic!("expected the invalid graph to prevent lookup");
    };
    let diagnostic = error.to_string();
    assert!(diagnostic.contains("dependency on an unknown step"));
    assert!(!diagnostic.contains("private"));
    Ok(())
}

#[test]
fn uses_the_same_file_size_limit_as_workflow_check() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("boundary.toml");
    let mut source = WORKFLOW.as_bytes().to_vec();
    source.push(b'#');
    source.resize(MAX_BYTES, b' ');
    fs::write(&path, &source)?;
    assert_eq!(inspect_step(&path, "base")?.id.as_str(), "base");

    source.push(b' ');
    fs::write(&path, &source)?;
    let Err(error @ WorkflowStepError::Check(WorkflowCheckError::Read { .. })) =
        inspect_step(&path, "base")
    else {
        panic!("expected the file to exceed the byte limit");
    };
    assert!(error.to_string().contains("exceeds the 1 MiB limit"));
    Ok(())
}
