use std::error::Error;

use agentor_mcp::{McpConfig, McpConfigError, McpServerId};

#[test]
fn validates_stdio_and_returns_sorted_ids() -> Result<(), McpConfigError> {
    let config = McpConfig::from_toml(
        r#"
        [servers.z-local]
        transport = "stdio"
        command = 'Z:\not-installed\PRIVATE_COMMAND.exe'
        args = ["", "PRIVATE_ARGUMENT"]
        env = { PRIVATE_NAME = "PRIVATE_VALUE", EMPTY = "" }

        [servers.A_1]
        transport = "stdio"
        command = "another-server"
        "#,
    )?;

    let ids: Vec<_> = config
        .server_ids()
        .iter()
        .map(McpServerId::as_str)
        .collect();
    assert_eq!(ids, ["A_1", "z-local"]);
    assert!(!format!("{config:#?}").contains("PRIVATE_"));
    assert!(McpConfig::from_toml("[servers]")?.server_ids().is_empty());
    Ok(())
}

#[test]
fn rejects_unknown_fields_wrong_types_and_duplicate_declarations() {
    for source in [
        "",
        "servers = []",
        "PRIVATE_FIELD = true\n[servers]",
        "[servers.local]\ncommand = 'server'",
        "[servers.local]\ntransport = 'stdio'",
        "[servers.local]\ntransport = 'PRIVATE_TRANSPORT'\ncommand = 'server'",
        "[servers.local]\ntransport = 'stdio'\ncommand = 12",
        "[servers.local]\ntransport = 'stdio'\ncommand = 'server'\nargs = ['ok', 12]",
        "[servers.local]\ntransport = 'stdio'\ncommand = 'server'\nenv = { A = 12 }",
        "[servers.local]\ntransport = 'stdio'\ncommand = 'server'\nPRIVATE_FIELD = 'PRIVATE_VALUE'",
        "[servers.local]\ntransport = 'stdio'\ncommand = 'server'\n[servers.local]",
        "[servers.PRIVATE_ID]\ntransport = \"PRIVATE_VALUE",
    ] {
        let Err(error) = McpConfig::from_toml(source) else {
            panic!("expected invalid TOML or schema for {source:?}");
        };
        assert!(matches!(error, McpConfigError::Toml { .. }));
        assert!(!format!("{error:?} {error}").contains("PRIVATE_"));
        assert!(error.source().is_none());
    }
}

#[test]
fn rejects_invalid_server_ids() {
    for id in ["", "with space", "with.dot", "розетка", "with/segment"] {
        let source = format!("[servers.\"{id}\"]\ntransport = 'stdio'\ncommand = 'server'");
        assert!(matches!(
            McpConfig::from_toml(&source),
            Err(McpConfigError::InvalidServerId)
        ));
    }
}

#[test]
fn rejects_malformed_stdio_values_without_retaining_them() {
    let cases = [
        (r#"command = " \t""#, McpConfigError::InvalidCommand),
        (
            r#"command = "PRIVATE_COMMAND\u0000""#,
            McpConfigError::InvalidCommand,
        ),
        (
            "command = 'server'\nargs = [\"PRIVATE_ARGUMENT\\u0000\"]",
            McpConfigError::InvalidArgument,
        ),
        (
            "command = 'server'\nenv = { '' = 'PRIVATE_VALUE' }",
            McpConfigError::InvalidEnvironmentName,
        ),
        (
            "command = 'server'\nenv = { 'PRIVATE_NAME=' = 'PRIVATE_VALUE' }",
            McpConfigError::InvalidEnvironmentName,
        ),
        (
            "command = 'server'\nenv = { A = \"PRIVATE_VALUE\\u0000\" }",
            McpConfigError::InvalidEnvironmentValue,
        ),
    ];
    for (fields, expected) in cases {
        let source = format!("[servers.local]\ntransport = 'stdio'\n{fields}");
        let Err(error) = McpConfig::from_toml(&source) else {
            panic!("expected invalid stdio fields for {source:?}");
        };
        assert_eq!(
            std::mem::discriminant(&error),
            std::mem::discriminant(&expected)
        );
        assert!(!format!("{error:?} {error}").contains("PRIVATE_"));
        assert!(error.source().is_none());
    }
}
