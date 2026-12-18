use std::{fs, process::Command};

#[test]
fn mcp_edits_preserve_other_servers_and_layer_precedence() -> Result<(), Box<dyn std::error::Error>>
{
    let sandbox = tempfile::tempdir()?;
    let root = sandbox.path().join("repo");
    fs::create_dir_all(root.join(".agentor"))?;
    let path = root.join(".agentor/mcp.toml");
    fs::write(
        &path,
        "# preserve me\n[servers.docs]\ntransport='stdio'\ncommand='private-command'\n",
    )?;
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_agentor"))
            .current_dir(&root)
            .env("HOME", sandbox.path())
            .env("USERPROFILE", sandbox.path())
            .arg("mcp")
            .args(args)
            .output()
    };
    let add = [
        "add",
        "design",
        "--url",
        "https://example.org/mcp",
        "--oauth",
    ];
    assert!(run(&add)?.status.success());
    let saved = fs::read_to_string(&path)?;
    assert!(saved.contains("# preserve me") && saved.contains("private-command"));
    assert!(!run(&add)?.status.success());
    assert!(
        !run(&["add", "bad", "--url", "http://example.org", "--oauth"])?
            .status
            .success()
    );
    assert_eq!(fs::read_to_string(&path)?, saved);
    assert!(
        run(&[
            "add",
            "design",
            "--local",
            "--url",
            "http://127.0.0.1:3845/mcp"
        ])?
        .status
        .success()
    );
    let list = String::from_utf8(run(&["list"])?.stdout)?;
    assert!(list.contains("design\tHTTP") && !list.contains("private-command"));
    assert!(run(&["remove", "design", "--local"])?.status.success());
    assert!(String::from_utf8(run(&["list"])?.stdout)?.contains("design\tneeds sign-in"));
    assert!(!run(&["tools", "docs"])?.status.success());
    Ok(())
}
