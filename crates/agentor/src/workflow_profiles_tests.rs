use std::{error::Error, fs};

use super::*;
use agentor_runtime::workflow_control::profiles::ConfigError;

const CONFIG: &str = r#"
[defaults]
model = "example/default"
[providers.example]
type = "openai-compatible"
base_url = "https://private.example/v1"
api_key_env = "PRIVATE_WORKFLOW_PROFILES_API_KEY"
[providers.example.models.default]
id = "default-model-id"
[providers.example.models.review]
id = "review\"model\\id"
[agents.Reviewer]
model = "example/review"
instructions = "private profile instructions"
"#;

#[test]
fn summarizes_only_safe_fields_in_declaration_order() -> Result<(), Box<dyn Error>> {
    let dir = tempfile::tempdir()?;
    let workflow = dir.path().join("workflow.toml");
    let config = dir.path().join("agentor.toml");
    fs::write(&config, CONFIG)?;
    fs::write(
        &workflow,
        r#"
[workflow]
name = "private workflow name"
[[steps]]
id = "z\"last"
agent = "Reviewer"
prompt = "private final prompt"
depends_on = ["a-first"]
[[steps]]
id = "a-first"
agent = "Reviewer"
prompt = "private initial prompt"
"#,
    )?;

    assert_eq!(
        validate(&workflow, &config)?.to_string(),
        "Step profiles: 2\n\"z\\\"last\"\t\"Reviewer\"\t\"review\\\"model\\\\id\"\n\
         \"a-first\"\t\"Reviewer\"\t\"review\\\"model\\\\id\""
    );
    Ok(())
}

#[test]
fn reports_every_missing_step_without_a_partial_summary() -> Result<(), Box<dyn Error>> {
    let dir = tempfile::tempdir()?;
    let workflow = dir.path().join("workflow.toml");
    let config = dir.path().join("agentor.toml");
    fs::write(&config, CONFIG)?;
    fs::write(
        &workflow,
        r#"
[workflow]
name = "check exact references"
[[steps]]
id = "valid"
agent = "Reviewer"
prompt = "private first prompt"
[[steps]]
id = "z-case"
agent = "reviewer"
prompt = "private second prompt"
[[steps]]
id = "a-whitespace"
agent = "Reviewer\n\u001b"
prompt = "private third prompt"
"#,
    )?;

    let Err(error @ WorkflowProfilesError::MissingProfiles(_)) = validate(&workflow, &config)
    else {
        panic!("expected unresolved profile references");
    };
    assert_eq!(
        error.to_string(),
        "missing workflow agent profiles: step \"z-case\" needs profile \"reviewer\", \
         step \"a-whitespace\" needs profile \"Reviewer\\n\\u{1b}\""
    );
    let WorkflowProfilesError::MissingProfiles(missing) = error else {
        unreachable!();
    };
    assert_eq!(missing[0].step_id.as_str(), "z-case");
    assert_eq!(missing[1].profile, "Reviewer\n\u{1b}");
    Ok(())
}

#[test]
fn propagates_typed_configuration_errors_with_escaped_diagnostics() -> Result<(), Box<dyn Error>> {
    let dir = tempfile::tempdir()?;
    let workflow = dir.path().join("workflow.toml");
    let config = dir.path().join("agentor.toml");
    fs::write(&workflow, "steps = []\n[workflow]\nname = 'empty'\n")?;
    fs::write(
        &config,
        CONFIG.to_owned()
            + r#"
[agents."invalid\nname"]
model = "example/review"
instructions = "private instructions"
"#,
    )?;

    let Err(error @ WorkflowProfilesError::Config(ConfigError::InvalidField { .. })) =
        validate(&workflow, &config)
    else {
        panic!("expected an invalid profile name");
    };
    let diagnostic = error.to_string();
    assert!(diagnostic.contains("agents.invalid\\nname"), "{diagnostic}");
    assert!(!diagnostic.contains('\n'));
    assert!(!diagnostic.contains("private"));
    Ok(())
}
