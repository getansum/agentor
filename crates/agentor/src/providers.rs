//! CLI and slash commands use the same operator prompts. Secrets never enter chat history.
use agentor_runtime::auth::{self, Kind, Method};
use agentor_tui::{PromptInput, PromptLine, TerminalInput};
use clap::{Args, Parser, Subcommand, ValueEnum};
use std::{
    error::Error,
    ffi::OsString,
    io::{self, Write},
};
type Result<T> = std::result::Result<T, Box<dyn Error>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Provider {
    Opencodex,
    #[value(name = "openai")]
    OpenAi,
    #[value(name = "openai-compatible")]
    Compatible,
    #[value(name = "zai", alias = "z-ai")]
    Zai,
    #[value(name = "yandex")]
    Yandex,
    Ollama,
    #[value(name = "llama-cpp", alias = "llama.cpp")]
    LlamaCpp,
}
impl Provider {
    fn kind(self) -> Kind {
        match self {
            Self::OpenAi => Kind::OpenAi,
            Self::Opencodex => Kind::Opencodex,
            Self::Compatible => Kind::Compatible,
            Self::Zai => Kind::Zai,
            Self::Yandex => Kind::Yandex,
            Self::Ollama => Kind::Ollama,
            Self::LlamaCpp => Kind::LlamaCpp,
        }
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Auth {
    Key,
    Chatgpt,
    Zai,
    Yandex,
    Env,
    None,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Protocol {
    ChatCompletions,
    Responses,
    OllamaNative,
}
impl Protocol {
    fn valid_for(self, kind: Kind) -> Result<()> {
        use auth::Protocol as ConfigProtocol;
        let requested = match self {
            Self::ChatCompletions => ConfigProtocol::ChatCompletions,
            Self::Responses => ConfigProtocol::Responses,
            Self::OllamaNative => ConfigProtocol::OllamaNative,
        };
        match kind.config_kind().local_protocol() {
            Some(ConfigProtocol::OllamaNative) if requested != ConfigProtocol::OllamaNative => {
                Err("Ollama uses --protocol ollama-native".into())
            }
            Some(ConfigProtocol::ChatCompletions)
                if requested != ConfigProtocol::ChatCompletions =>
            {
                Err("llama.cpp uses --protocol chat-completions".into())
            }
            None if requested == ConfigProtocol::OllamaNative => {
                Err("--protocol ollama-native requires Ollama".into())
            }
            _ if kind == Kind::OpenAi && requested != ConfigProtocol::Responses => {
                Err("Native OpenAI uses Responses".into())
            }
            _ => Ok(()),
        }
    }
}

#[derive(Debug, Default, PartialEq, Eq, Args)]
pub(crate) struct Login {
    provider: Option<Provider>,
    #[arg(long)]
    name: Option<String>,
    #[arg(long)]
    url: Option<String>,
    #[arg(long)]
    account: Option<String>,
    #[arg(long)]
    method: Option<Auth>,
    #[arg(long)]
    env: Option<String>,
    #[arg(long)]
    folder: Option<String>,
    #[arg(long)]
    yc_profile: Option<String>,
    #[arg(long)]
    protocol: Option<Protocol>,
}
#[derive(Debug, PartialEq, Eq, Subcommand)]
pub(crate) enum Manage {
    Login(Login),
    List {
        #[arg(long)]
        json: bool,
    },
    Status {
        #[arg(long)]
        json: bool,
    },
    Switch {
        provider: String,
        account: String,
    },
    Logout {
        provider: String,
        account: Option<String>,
    },
}
#[derive(Debug, PartialEq, Eq, Subcommand)]
pub(crate) enum Action {
    Auth {
        #[command(subcommand)]
        action: Manage,
    },
    Models {
        action: Option<String>,
        target: Option<String>,
        #[arg(long)]
        refresh: bool,
        #[arg(long)]
        json: bool,
    },
}
#[derive(Parser)]
struct Options {
    #[command(subcommand)]
    action: Action,
}
pub(crate) fn parse(args: &[OsString]) -> io::Result<crate::cli::Command> {
    Options::try_parse_from(std::iter::once(OsString::from("agentor")).chain(args.iter().cloned()))
        .map(|o| crate::cli::Command::Providers(o.action))
        .map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "Invalid arguments. See agentor auth --help or agentor models --help",
            )
        })
}

fn ask(
    input: &mut impl PromptInput,
    output: &mut impl Write,
    prompt: &str,
    default: &str,
) -> Result<String> {
    let PromptLine::Submitted(line) = input.read_prompt(output, prompt, false)? else {
        return Err("Connection cancelled".into());
    };
    let text = line.trim();
    Ok(if text.is_empty() { default } else { text }.to_owned())
}
fn choose(
    input: &mut impl PromptInput,
    output: &mut impl Write,
    title: &str,
    options: &[&str],
) -> Result<usize> {
    crate::console::choose(
        input,
        output,
        title,
        options.iter().map(|s| s.to_string()).collect(),
    )?
    .ok_or_else(|| "Connection cancelled".into())
}

pub(crate) async fn connect(
    args: Login,
    input: &mut impl PromptInput,
    output: &mut impl Write,
) -> Result<String> {
    let kind = match args.provider {
        Some(provider) => provider.kind(),
        None => [
            Kind::OpenAi,
            Kind::Opencodex,
            Kind::Compatible,
            Kind::Zai,
            Kind::Yandex,
            Kind::Ollama,
            Kind::LlamaCpp,
        ][choose(
            input,
            output,
            "Connect provider > ",
            &[
                "OpenAI · ChatGPT subscription or API key",
                "opencodex · your server",
                "OpenAI-compatible · custom endpoint",
                "z.ai · GLM Coding Plan",
                "Yandex AI Studio · subscription via yc",
                "Ollama · running server",
                "llama.cpp · running llama-server",
            ],
        )?],
    };
    if let Some(protocol) = args.protocol {
        protocol.valid_for(kind)?;
    }
    let local_url = kind.config_kind().local_default_base_url();
    let name = match args.name {
        Some(s) => s,
        None if local_url.is_some() => kind.name().into(),
        None if kind == Kind::OpenAi => "openai".into(),
        None if kind == Kind::Yandex => "yandex".into(),
        None if kind == Kind::Zai => "zai".into(),
        None => ask(
            input,
            output,
            &format!("Connection name [{}] > ", kind.name()),
            kind.name(),
        )?,
    };
    let url = match (kind, args.url, local_url) {
        (Kind::OpenAi, Some(_), _) => return Err("OpenAI uses a fixed endpoint".into()),
        (Kind::OpenAi, None, _) => String::new(),
        (Kind::Yandex, None, _) => "https://apps.ai.api.cloud.yandex.net/v1".into(),
        (Kind::Zai, None, _) => Kind::ZAI_CODING_URL.into(),
        (_, Some(s), _) => s,
        (_, None, Some(default)) if args.provider.is_none() => ask(
            input,
            output,
            &format!("Server root URL [{default}] > "),
            default,
        )?,
        (_, None, Some(default)) => default.into(),
        (_, None, None) => ask(input, output, "API base URL (including /v1) > ", "")?,
    };
    let method = match args.method {
        Some(m) => m,
        None if args.env.is_some() => Auth::Env,
        None if kind == Kind::OpenAi => [Auth::Chatgpt, Auth::Key][choose(
            input,
            output,
            "Sign in > ",
            &["Sign in with ChatGPT", "API key"],
        )?],
        None if kind == Kind::Yandex => Auth::Yandex,
        None if kind == Kind::Zai => [Auth::Zai, Auth::Key, Auth::Env][choose(
            input,
            output,
            "Sign in > ",
            &[
                "Sign in with z.ai in browser",
                "API key",
                "Environment variable",
            ],
        )?],
        None if kind == Kind::Opencodex => Auth::Key,
        None if local_url.is_some() && args.provider.is_some() => Auth::None,
        None if local_url.is_some() => [Auth::None, Auth::Key, Auth::Env][choose(
            input,
            output,
            "Authentication > ",
            &["None", "API key", "Environment variable"],
        )?],
        None => [Auth::Key, Auth::Env, Auth::None][choose(
            input,
            output,
            "Authentication > ",
            &["API key", "Environment variable", "None"],
        )?],
    };
    if args.env.is_some() && method != Auth::Env {
        return Err("--env requires --method env".into());
    }
    let responses = match args.protocol {
        Some(Protocol::Responses) => true,
        Some(_) => false,
        None if kind == Kind::Compatible => {
            choose(
                input,
                output,
                "Protocol > ",
                &["Chat Completions", "Responses"],
            )? == 1
        }
        None => kind == Kind::OpenAi,
    };
    let has_yc_profile = args.yc_profile.is_some();
    let yandex_method = matches!(method, Auth::Yandex);
    let method = match method {
        Auth::Chatgpt => {
            writeln!(
                output,
                "Complete sign-in in your browser. Ctrl+C to cancel."
            )?;
            Method::ChatGpt
        }
        Auth::Zai => {
            if kind != Kind::Zai {
                return Err("z.ai sign-in requires provider zai".into());
            }
            writeln!(
                output,
                "Complete sign-in in your browser. Ctrl+C to cancel."
            )?;
            Method::Zai
        }
        Auth::Yandex => {
            if kind != Kind::Yandex {
                return Err("Yandex sign-in requires --provider yandex".into());
            }
            writeln!(
                output,
                "Открываю Yandex Cloud CLI. Если появится браузер, завершите вход. Ctrl+C отменяет."
            )?;
            Method::Yandex {
                profile: args.yc_profile,
            }
        }
        Auth::Key => {
            if !input.is_interactive() {
                return Err(
                    "API key input requires a terminal. For automation use --method env --env NAME"
                        .into(),
                );
            }
            Method::Key(agentor_tui::prompt_secret("API key (hidden) > ")?)
        }
        Auth::Env => Method::Environment(match args.env {
            Some(s) => s,
            None => ask(input, output, "Environment variable > ", "")?,
        }),
        Auth::None => Method::Anonymous,
    };
    if kind != Kind::Yandex && (args.folder.is_some() || has_yc_profile) {
        return Err("--folder and --yc-profile are only valid for Yandex AI Studio".into());
    }
    if has_yc_profile && !yandex_method {
        return Err("--yc-profile requires --method yandex".into());
    }
    let login = auth::login(auth::Login {
        name: &name,
        kind,
        url: &url,
        account: args.account.as_deref().unwrap_or("default"),
        method,
        responses,
        folder: args.folder.as_deref(),
    });
    let count = tokio::select! {result=login=>result?,_=tokio::signal::ctrl_c()=>return Err("Connection cancelled".into())};
    writeln!(
        output,
        "Saved [providers.{name}] in ~/.config/agentor/config.toml"
    )?;
    match count {
        Some(n) => writeln!(output, "Connected · {name} · {n} models")?,
        None => writeln!(
            output,
            "Signed in, but the model list is unavailable. Retry: agentor models refresh {name}"
        )?,
    }
    Ok(name)
}

async fn list(check: bool, json: bool, output: &mut impl Write) -> Result<()> {
    let rows = auth::list(check).await?;
    if json {
        writeln!(output, "{}", serde_json::to_string(&rows)?)?;
        return Ok(());
    }
    if rows.is_empty() {
        writeln!(output, "No providers. Run agentor auth login")?;
    }
    for row in rows {
        writeln!(
            output,
            "{:<22} {:<16} {:<14} {}",
            row.provider, row.account, row.method, row.status
        )?;
    }
    Ok(())
}
async fn logout(name: &str, account: Option<&str>, output: &mut impl Write) -> Result<()> {
    let revoked = auth::logout(name, account).await?;
    writeln!(output, "Disconnected · {name}")?;
    if !revoked {
        writeln!(output, "Remote revocation was not confirmed.")?;
    }
    Ok(())
}
fn pick_default(
    input: &mut impl PromptInput,
    output: &mut impl Write,
    provider: Option<&str>,
) -> Result<()> {
    if !input.is_interactive() {
        return Err("Usage: agentor models use PROVIDER/MODEL".into());
    }
    let dir = std::env::current_dir()?;
    let mut items: Vec<_> = auth::models(&dir, provider, false)?
        .into_iter()
        .map(|m| m.name)
        .collect();
    if items.is_empty() {
        writeln!(
            output,
            "No models. Run agentor auth login or agentor models refresh."
        )?;
        return Ok(());
    }
    let skip = items.len();
    items.push("Keep current default".into());
    if let Some(i) = crate::console::choose(input, output, "Default model > ", items.clone())?
        && i < skip
    {
        auth::set_default(&dir, &items[i])?;
        writeln!(output, "Default model · {}", items[i])?;
    }
    Ok(())
}

pub(crate) async fn run(action: Action) -> Result<()> {
    match action {
        Action::Auth { action } => match action {
            Manage::Login(args) => {
                let (mut input, mut output) = TerminalInput::open();
                let name = connect(args, &mut input, &mut output).await?;
                if input.is_interactive() {
                    pick_default(&mut input, &mut output, Some(&name))?;
                }
            }
            Manage::List { json } => list(false, json, &mut io::stdout()).await?,
            Manage::Status { json } => list(true, json, &mut io::stdout()).await?,
            Manage::Logout { provider, account } => {
                logout(&provider, account.as_deref(), &mut io::stdout()).await?
            }
            Manage::Switch { provider, account } => {
                auth::switch(&provider, &account)?;
                println!("Active · {provider} · {account}");
            }
        },
        Action::Models {
            action,
            target,
            refresh,
            json,
        } => {
            let dir = std::env::current_dir()?;
            let (provider, refresh) = match (action.as_deref(), target.as_deref()) {
                (Some("list"), provider) => (provider, refresh),
                (Some("refresh"), provider) => (provider, true),
                (Some("use" | "default"), model) => {
                    if json || refresh {
                        return Err("Usage: agentor models use [PROVIDER/MODEL]".into());
                    }
                    if let Some(key) = model {
                        auth::set_default(&dir, key)?;
                        println!("Default model · {key}");
                        return Ok(());
                    }
                    let (mut input, mut output) = TerminalInput::open();
                    return pick_default(&mut input, &mut output, None);
                }
                (provider, None) => (provider, refresh),
                _ => return Err("See agentor models --help".into()),
            };
            let rows = auth::models(&dir, provider, refresh)?;
            if json {
                println!("{}", serde_json::to_string(&rows)?);
            } else {
                if rows.is_empty() {
                    println!("No models. Run agentor auth login or agentor models refresh.");
                    return Ok(());
                }
                println!("{:<48} {:>10} {:>10}", "MODEL", "CONTEXT", "OUTPUT");
                let limit = |v: Option<u32>| v.map_or_else(|| "—".into(), |n| n.to_string());
                for row in rows {
                    let alias = if row.name.split_once('/').is_some_and(|(_, id)| id != row.id) {
                        format!(" → {}", row.id)
                    } else {
                        String::new()
                    };
                    println!(
                        "{:<48} {:>10} {:>10}{alias}",
                        row.name,
                        limit(row.context_window),
                        limit(row.max_output_tokens)
                    );
                }
            }
        }
    }
    Ok(())
}

pub(crate) async fn slash(
    command: &str,
    arg: &str,
    input: &mut impl PromptInput,
    output: &mut impl Write,
) -> Result<Option<String>> {
    match command {
        "/providers" => list(false, false, output).await.map(|_| None),
        "/connect" => {
            let provider = if arg.is_empty() {
                None
            } else {
                Some(Provider::from_str(arg, false).map_err(
                    |_| "Choose openai, opencodex, openai-compatible, yandex, ollama or llama-cpp",
                )?)
            };
            connect(
                Login {
                    provider,
                    ..Default::default()
                },
                input,
                output,
            )
            .await
            .map(Some)
        }
        _ => {
            let mut args = arg.split_whitespace();
            let name = args.next().ok_or("Usage: /disconnect PROVIDER [ACCOUNT]")?;
            let account = args.next();
            if args.next().is_some() {
                return Err("Usage: /disconnect PROVIDER [ACCOUNT]".into());
            }
            logout(name, account, output).await.map(|_| None)
        }
    }
}
