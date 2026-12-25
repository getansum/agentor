use std::{
    fs,
    io::{BufRead, BufReader, Write},
    net::TcpListener,
};
#[path = "support/binary.rs"]
mod binary;
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[test]
fn zai_login_uses_compatible_catalog_and_saves_connection() -> Result<()> {
    let (home, root) = catalog_fixture(
        "GET /api/coding/paas/v4/models ",
        true,
        r#"{"data":[{"id":"glm-5.4"}]}"#,
    )?;
    let url = format!("{root}/api/coding/paas/v4");
    cli(
        &home,
        &[
            "auth",
            "login",
            "zai",
            "--url",
            &url,
            "--env",
            "TEST_AUTH_KEY",
        ],
    )?;
    let config = fs::read_to_string(home.path().join(".config/agentor/config.toml"))?;
    assert!(config.contains("[providers.zai]"));
    assert!(config.contains("openai-compatible"));
    assert!(cli(&home, &["models", "list", "--json"])?.contains("glm-5.4"));
    Ok(())
}

fn fixture() -> Result<(tempfile::TempDir, String)> {
    let (home, root) = catalog_fixture(
        "GET /v1/models ",
        true,
        r#"{"data":[{"id":"sample","context_window":32000,"max_output_tokens":1000}]}"#,
    )?;
    Ok((home, format!("{root}/v1")))
}

fn catalog_fixture(
    request_line: &'static str,
    require_key: bool,
    body: &'static str,
) -> Result<(tempfile::TempDir, String)> {
    let home = tempfile::tempdir()?;
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let url = format!("http://{}", listener.local_addr()?);
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let headers = BufReader::new(&stream)
                .lines()
                .map_while(std::result::Result::ok)
                .take_while(|line| !line.is_empty())
                .collect::<Vec<_>>();
            let authorization = headers.iter().find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("authorization")
                    .then_some(value.trim())
            });
            let status = if !headers.first().is_some_and(|s| s.starts_with(request_line)) {
                "404 Not Found"
            } else if authorization == require_key.then_some("Bearer fixture") {
                "200 OK"
            } else {
                "401 Unauthorized"
            };
            let _ = write!(
                stream,
                "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
        }
    });
    Ok((home, url))
}
fn cli(home: &tempfile::TempDir, args: &[&str]) -> Result<String> {
    let result = binary::agentor()
        .args(args)
        .current_dir(home.path())
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .env("TEST_AUTH_KEY", "fixture")
        .output()?;
    if !result.status.success() {
        return Err(String::from_utf8(result.stderr)?.into());
    }
    let text = String::from_utf8(result.stdout)?;
    assert!(!text.contains("fixture"));
    Ok(text)
}

#[test]
fn opencodex_first_connection_validates_and_seeds_models() -> Result<()> {
    let (home, url) = fixture()?;
    let path = home.path().join(".config/agentor/config.toml");
    let login = |method: &str| {
        cli(
            &home,
            &[
                "auth",
                "login",
                "opencodex",
                "--name",
                "office",
                "--url",
                &url,
                "--method",
                method,
            ],
        )
    };
    assert!(login("none").is_err());
    assert!(!path.exists());
    assert_eq!(cli(&home, &["models", "list", "--json"])?.trim(), "[]");
    cli(
        &home,
        &[
            "auth",
            "login",
            "opencodex",
            "--name",
            "office",
            "--url",
            &url,
            "--env",
            "TEST_AUTH_KEY",
        ],
    )?;
    cli(
        &home,
        &[
            "auth",
            "login",
            "opencodex",
            "--name",
            "second",
            "--url",
            &url,
            "--env",
            "TEST_AUTH_KEY",
        ],
    )?;
    let all = cli(&home, &["models", "list", "--json"])?;
    assert!(all.contains("office/sample") && all.contains("second/sample"));
    assert_eq!(cli(&home, &["models", "--json"])?, all);
    let office = cli(&home, &["models", "list", "office", "--json"])?;
    assert!(office.contains("office/sample") && !office.contains("second/sample"));
    assert_eq!(cli(&home, &["models", "office", "--json"])?, office);
    assert_eq!(cli(&home, &["models", "refresh", "--json"])?, all);
    cli(&home, &["models", "use", "office/sample"])?;
    let saved = fs::read_to_string(path)?;
    assert!(saved.contains("office/sample") && !saved.contains("fixture"));
    assert!(saved.contains("type = \"openai-compatible\""));
    Ok(())
}

#[test]
fn local_login_verifies_catalog_and_selects_discovered_model() -> Result<()> {
    for (kind, request, body, expected_protocol, model, require_key) in [
        (
            "ollama",
            "GET /api/tags ",
            r#"{"models":[{"name":"vendor/sample:tag","model":"vendor/sample:tag"}]}"#,
            "ollama-native",
            "ollama/vendor/sample:tag",
            false,
        ),
        (
            "llama-cpp",
            "GET /v1/models ",
            r#"{"data":[{"id":"sample"}]}"#,
            "chat-completions",
            "llama-cpp/sample",
            true,
        ),
    ] {
        let (home, url) = catalog_fixture(request, require_key, body)?;
        let path = home.path().join(".config/agentor/config.toml");
        let mut args = vec!["auth", "login", kind, "--url", &url];
        let mut bad_args = args.clone();
        bad_args.extend(["--protocol", "responses"]);
        assert!(
            cli(&home, &bad_args)
                .unwrap_err()
                .to_string()
                .contains("uses --protocol")
        );
        assert!(!path.exists());
        if require_key {
            assert!(cli(&home, &args).is_err());
            assert!(!path.exists());
            args.extend(["--env", "TEST_AUTH_KEY"]);
        }
        cli(&home, &args)?;
        assert!(cli(&home, &["auth", "status", "--json"])?.contains("connected"));
        assert!(cli(&home, &["models", "list", kind, "--json"])?.contains(model));
        cli(&home, &["models", "use", model])?;
        let saved = fs::read_to_string(path)?;
        assert!(saved.contains(&format!("protocol = \"{expected_protocol}\"")));
        assert!(saved.contains(&format!("model = \"{model}\"")));
        assert!(!saved.contains("fixture"));
    }
    Ok(())
}

#[test]
fn automatic_key_upgrade_switch_and_logout() -> Result<()> {
    let (home, url) = fixture()?;
    let dir = home.path().join(".config/agentor");
    fs::create_dir_all(&dir)?;
    let path = dir.join("config.toml");
    fs::write(
        &path,
        format!(
            "# keep\n[providers.office]\ntype='openai-compatible'\nbase_url='{url}'\napi_key='fixture'\n"
        ),
    )?;
    assert!(cli(&home, &["auth", "migrate"]).is_err());
    assert!(fs::read_to_string(&path)?.contains("fixture"));
    assert!(cli(&home, &["auth", "list", "--json"])?.contains("active"));
    let saved = fs::read_to_string(&path)?;
    assert!(saved.contains("# keep") && !saved.contains("fixture"));
    cli(&home, &["auth", "list"])?;
    assert_eq!(saved, fs::read_to_string(&path)?);
    cli(&home, &["auth", "switch", "office", "default"])?;
    assert!(cli(&home, &["auth", "status", "--json"])?.contains("connected"));
    cli(&home, &["auth", "logout", "office"])?;
    assert!(cli(&home, &["auth", "list"])?.contains("disconnected"));
    Ok(())
}
