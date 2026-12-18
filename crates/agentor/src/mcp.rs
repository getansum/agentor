use crate::{
    cli::{Command, GitTrust},
    git_trust, user_home,
};
use agentor_runtime::{
    WorkspaceTrust,
    mcp_check::{self, Layer},
    project_data,
};
use clap::{Args, Parser, Subcommand};
use std::{env, error::Error, ffi::OsString, io, path::PathBuf};

#[derive(Parser)]
struct Mcp {
    #[command(subcommand)]
    action: Action,
}

#[derive(Debug, PartialEq, Eq, Args)]
pub(crate) struct Target {
    server: String,
    #[arg(long, conflicts_with = "local")]
    global: bool,
    #[arg(long)]
    local: bool,
}

#[derive(Debug, PartialEq, Eq, Subcommand)]
pub(crate) enum Action {
    List,
    Check {
        path: PathBuf,
    },
    Add {
        #[command(flatten)]
        target: Target,
        #[arg(long)]
        url: String,
        #[arg(long)]
        oauth: bool,
    },
    Remove(Target),
    Auth {
        server: String,
        #[arg(long)]
        global: bool,
    },
    Logout {
        server: String,
        #[arg(long)]
        global: bool,
    },
    Call {
        server: String,
        tool: String,
        #[arg(long, default_value = "{}")]
        arguments: String,
        #[arg(
            long,
            required_unless_present = "trust_db",
            conflicts_with = "trust_db"
        )]
        trust_workspace: bool,
        #[arg(long)]
        trust_db: Option<PathBuf>,
    },
    Tools {
        server: String,
        #[arg(long)]
        cursor: Option<String>,
        #[arg(
            long,
            required_unless_present = "trust_db",
            conflicts_with = "trust_db"
        )]
        trust_workspace: bool,
        #[arg(long)]
        trust_db: Option<PathBuf>,
    },
}

pub(crate) fn parse(args: &[OsString]) -> io::Result<Command> {
    Mcp::try_parse_from(args)
        .map(|m| Command::Mcp(m.action))
        .map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "Invalid MCP command. See agentor mcp --help",
            )
        })
}

pub(crate) async fn run(action: Action) -> Result<(), Box<dyn Error>> {
    let home = user_home();
    let global = || {
        home.as_deref()
            .map(|home| Layer::Global.path(home))
            .ok_or("user home unavailable")
    };
    let workspace = || project_data::workspace(&env::current_dir()?, false);
    let target_path = |target: &Target| -> Result<PathBuf, Box<dyn Error>> {
        if target.global {
            return Ok(global()?);
        }
        let layer = if target.local {
            Layer::Local
        } else {
            Layer::Project
        };
        Ok(layer.path(workspace()?.as_path()))
    };
    let config = |global_only: bool| -> Result<_, Box<dyn Error>> {
        Ok(if global_only {
            mcp_check::check(&global()?)?
        } else {
            mcp_check::discover(home.as_deref(), workspace()?.as_path())?
        })
    };
    match action {
        Action::Check { path } => println!("{}", mcp_check::check(&path)?),
        Action::List => {
            let summary = config(false)?;
            println!("MCP servers: {}", summary.servers().len());
            for server in summary.servers() {
                println!("{server}\t{}", summary.status(server)?);
            }
        }
        Action::Add { target, url, oauth } => {
            let path = target_path(&target)?;
            mcp_check::add_remote(&path, &target.server, &url, oauth)?;
            println!("Added {} to {}", target.server, path.display());
        }
        Action::Remove(target) => {
            let path = target_path(&target)?;
            mcp_check::remove(&path, &target.server)?;
            println!("Removed {} from {}", target.server, path.display());
        }
        Action::Auth { server, global } => {
            let summary = config(global)?;
            eprintln!("Starting browser sign-in for {server}. Press Ctrl+C to cancel.");
            tokio::select! {
                result = summary.login(&server) => result?,
                signal = tokio::signal::ctrl_c() => { signal?; return Err("MCP sign-in cancelled".into()); }
            }
            println!("Signed in to {server}");
        }
        Action::Logout { server, global } => {
            config(global)?.logout(&server).await?;
            println!("Removed local credentials for {server}");
        }
        Action::Call {
            server,
            tool,
            arguments,
            trust_workspace,
            trust_db,
        } => {
            let root = workspace()?;
            if !trust_workspace
                && git_trust(
                    GitTrust::Stored(trust_db.ok_or("missing trust database")?),
                    root.as_path(),
                )? != WorkspaceTrust::Trusted
            {
                return Err("MCP requires a trusted workspace".into());
            }
            let summary = mcp_check::discover(home.as_deref(), root.as_path())?;
            let args = serde_json::from_str(&arguments)?;
            tokio::select! {
                result=summary.call(root.as_path(),&server,tool,args)=>println!("{}",result?),
                signal=tokio::signal::ctrl_c()=>{signal?;return Err("MCP cancelled; the call may have taken effect".into())}
            }
        }
        Action::Tools {
            server,
            cursor,
            trust_db,
            trust_workspace,
        } => {
            let root = workspace()?;
            if !trust_workspace
                && git_trust(
                    GitTrust::Stored(trust_db.ok_or("missing trust database")?),
                    root.as_path(),
                )? != WorkspaceTrust::Trusted
            {
                return Err("MCP requires a trusted workspace".into());
            }
            let summary = mcp_check::discover(home.as_deref(), root.as_path())?;
            println!("{}", summary.tools(root.as_path(), &server, cursor).await?);
        }
    }
    Ok(())
}
