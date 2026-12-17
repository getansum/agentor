use std::{env, fs, io, path::PathBuf};

use tracing::level_filters::LevelFilter;
use tracing_appender::rolling::{RollingFileAppender, Rotation};
use tracing_subscriber::{filter::filter_fn, layer::SubscriberExt, util::SubscriberInitExt};

/// The CLI owns the subscriber. Library users can install their own.
pub(crate) fn init(home: Option<PathBuf>) -> io::Result<()> {
    let level = env::var_os("AGENTOR_LOG").unwrap_or_else(|| "info".into());
    let level = level
        .to_str()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "AGENTOR_LOG must be UTF-8"))?
        .parse::<LevelFilter>()
        .map_err(io::Error::other)?;
    if level == LevelFilter::OFF {
        return Ok(());
    }
    let Some(directory) = env::var_os("AGENTOR_LOG_DIR")
        .map(PathBuf::from)
        .or_else(|| home.map(|home| home.join(".config/agentor/logs")))
    else {
        return Ok(());
    };

    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(&directory)?;
    let writer = RollingFileAppender::builder()
        .rotation(Rotation::DAILY)
        .filename_prefix("agentor")
        .filename_suffix("jsonl")
        .max_log_files(14)
        .build(directory)
        .map_err(io::Error::other)?;
    let format = tracing_subscriber::fmt::layer()
        .json()
        .with_ansi(false)
        .with_writer(writer)
        .with_current_span(false)
        .with_span_list(true)
        .log_internal_errors(true);
    tracing_subscriber::registry()
        .with(filter_fn(move |metadata| {
            (metadata.target() == "agentor"
                || metadata.target().starts_with("agentor::")
                || metadata.target().starts_with("agentor_"))
                && (metadata.is_span() || *metadata.level() <= level)
        }))
        .with(format)
        .try_init()
        .map_err(io::Error::other)?;
    let previous_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |panic| {
        let location = panic.location();
        tracing::error!(
            event = "panic",
            file = location.map(std::panic::Location::file),
            line = location.map(std::panic::Location::line),
            column = location.map(std::panic::Location::column)
        );
        previous_hook(panic);
    }));
    Ok(())
}

pub(crate) fn run_span() -> tracing::Span {
    let mut random = [0_u8; 16];
    let run_id = getrandom::fill(&mut random)
        .ok()
        .map(|()| format!("{:032x}", u128::from_be_bytes(random)));
    tracing::info_span!(
        "run",
        run_id,
        pid = std::process::id(),
        version = env!("CARGO_PKG_VERSION"),
        session_id = tracing::field::Empty
    )
}
