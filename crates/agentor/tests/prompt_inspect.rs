use std::{fs, io, process::Command};

#[test]
fn prompt_inspection_hides_text_unless_requested_and_does_not_open_session() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    fs::write(root.join("AGENTS.md"), "Project instruction fixture")?;
    fs::write(root.join("validation.md"), "Validation override fixture")?;
    fs::write(
        root.join("config.toml"),
        r#"
[defaults]
model = "local/reader"
[providers.local]
type = "openai-compatible"
base_url = "http://127.0.0.1:1/v1"
api_key = "fixture"
[providers.local.models.reader]
id = "fixture"
[agents.Reader]
model = "local/reader"
instructions = "Profile instruction fixture"
[prompts.sections]
validation = "validation.md"
"#,
    )?;
    let run = |extra: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_agentor"))
            .current_dir(root)
            .args([
                "prompt",
                "inspect",
                "--config",
                "config.toml",
                "--agent",
                "Reader",
            ])
            .args(extra)
            .output()
    };
    let metadata = run(&[])?;
    assert!(metadata.status.success(), "{metadata:?}");
    let json: serde_json::Value = serde_json::from_slice(&metadata.stdout)?;
    let sections = json["sections"].as_array().unwrap();
    for name in ["validation", "Reader", "AGENTS.md"] {
        assert!(sections.iter().any(|section| section["name"] == name));
    }
    let metadata = String::from_utf8_lossy(&metadata.stdout);
    let text = run(&["--show-text"])?;
    assert!(text.status.success(), "{text:?}");
    let text = String::from_utf8_lossy(&text.stdout);
    for instruction in [
        "git --no-pager diff --cached --check",
        "Do not create Git commits unless the user explicitly asks you to commit.",
        "Validation override fixture",
        "Profile instruction fixture",
        "Project instruction fixture",
    ] {
        assert!(!metadata.contains(instruction));
        assert!(text.contains(instruction));
    }
    assert!(!root.join(".agentor").exists());
    Ok(())
}
