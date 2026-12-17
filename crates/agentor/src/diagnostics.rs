use agentor_runtime::project_data::ProjectLogs;
use std::{env, fs, io, path::PathBuf, sync::Mutex};
use tracing_subscriber::fmt::writer::BoxMakeWriter;

use tracing::level_filters::LevelFilter;
use tracing_appender::rolling::{RollingFileAppender, Rotation};
use tracing_subscriber::{filter::filter_fn, layer::SubscriberExt, util::SubscriberInitExt};

/// The CLI owns the subscriber. Library users can install their own.
pub(crate) fn init(session: bool) -> io::Result<()> {
    let level = env::var_os("AGENTOR_LOG").unwrap_or_else(|| "info".into());
    let level = level
        .to_str()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "AGENTOR_LOG must be UTF-8"))?
        .parse::<LevelFilter>()
        .map_err(io::Error::other)?;
    if level == LevelFilter::OFF {
        return Ok(());
    }
    let writer = match env::var_os("AGENTOR_LOG_DIR") {
        Some(path) => BoxMakeWriter::new(explicit_directory(PathBuf::from(path))?),
        None if session => BoxMakeWriter::new(Mutex::new(DailyLog::open()?)),
        None => return Ok(()),
    };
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

fn explicit_directory(directory: PathBuf) -> io::Result<RollingFileAppender> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(&directory)?;
    RollingFileAppender::builder()
        .rotation(Rotation::DAILY)
        .filename_prefix("agentor")
        .filename_suffix("jsonl")
        .max_log_files(14)
        .build(directory)
        .map_err(io::Error::other)
}

struct DailyLog {
    logs: ProjectLogs,
    day: i64,
    file: fs::File,
}

impl DailyLog {
    fn open() -> io::Result<Self> {
        let logs = ProjectLogs::prepare(&env::current_dir()?)
            .map_err(|e| io::Error::other(e.to_string()))?;
        let now = jiff::Timestamp::now();
        let file = logs.open_day(&now.strftime("%Y-%m-%d").to_string())?;
        Ok(Self {
            logs,
            day: now.as_second().div_euclid(86400),
            file,
        })
    }
}

impl io::Write for DailyLog {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let now = jiff::Timestamp::now();
        let day = now.as_second().div_euclid(86400);
        if self.day != day {
            self.file = self.logs.open_day(&now.strftime("%Y-%m-%d").to_string())?;
            self.day = day;
        }
        self.file.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

pub(crate) fn run_span() -> tracing::Span {
    let binary = env::current_exe().and_then(fs::metadata).ok();
    let built = binary
        .as_ref()
        .and_then(|meta| meta.modified().ok())
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok());
    let mut random = [0_u8; 16];
    let run_id = getrandom::fill(&mut random)
        .ok()
        .map(|()| format!("{:032x}", u128::from_be_bytes(random)));
    tracing::info_span!(
        "run",
        run_id,
        pid = std::process::id(),
        version = env!("CARGO_PKG_VERSION"),
        binary_bytes = binary.as_ref().map(fs::Metadata::len),
        binary_mtime_ms = built.map(|time| time.as_millis() as u64),
        debug_build = cfg!(debug_assertions),
        revision = option_env!("AGENTOR_BUILD_REVISION"),
        session_id = tracing::field::Empty
    )
}
