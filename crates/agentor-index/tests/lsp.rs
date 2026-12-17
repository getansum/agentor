use agentor_index::{LanguageServer, Position, Query};

#[tokio::test]
#[ignore = "requires AGENTOR_TEST_LSP with the absolute rust-analyzer executable path"]
async fn rust_analyzer_resolves_a_local_definition() -> Result<(), Box<dyn std::error::Error>> {
    let root = tempfile::tempdir()?;
    let program = std::env::var_os("AGENTOR_TEST_LSP").ok_or("missing AGENTOR_TEST_LSP")?;
    let path = root.path().join("example.rs");
    let text = "fn f() { let number = 1; let _value = number; }\n";
    std::fs::write(&path, text)?;
    let mut server = LanguageServer::new(root.path(), program.into(), Vec::new())?;
    let position = Position::new(
        0,
        u32::try_from(text.rfind("number").ok_or("fixture position")?)?,
    );
    let result = server
        .query(
            &path,
            "rust".into(),
            text.into(),
            Query::Definition(position),
        )
        .await?;
    assert!(!result.is_null(), "{result}");
    Ok(())
}
