use std::{
    fs,
    io::{BufRead, BufReader, Write},
    net::TcpListener,
    process::Command,
};
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn fixture() -> Result<(tempfile::TempDir, String)> {
    let home = tempfile::tempdir()?;
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let url = format!("http://{}/v1", listener.local_addr()?);
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let headers = BufReader::new(&stream)
                .lines()
                .map_while(std::result::Result::ok)
                .take_while(|line| !line.is_empty())
                .collect::<Vec<_>>();
            let valid = headers
                .first()
                .is_some_and(|s| s.starts_with("GET /v1/models "))
                && headers
                    .iter()
                    .any(|s| s.eq_ignore_ascii_case("authorization: Bearer fixture"));
            let status = if valid { "200 OK" } else { "401 Unauthorized" };
            let body =
                r#"{"data":[{"id":"sample","context_window":32000,"max_output_tokens":1000}]}"#;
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
    let result = Command::new(env!("CARGO_BIN_EXE_agentor"))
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
    Ok(())
}

#[test]
#[ignore = "requires OS credential manager"]
fn automatic_key_upgrade_switch_and_logout() -> Result<()> {
    let (home, url) = fixture()?;
    let dir = home.path().join(".config/agentor");
    fs::create_dir_all(&dir)?;
    let path = dir.join("config.toml");
    fs::write(
        &path,
        format!(
            "# keep\n[providers.office]\ntype='opencodex'\nbase_url='{url}'\napi_key='fixture'\n"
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
