#![cfg_attr(all(windows, not(test)), windows_subsystem = "windows")]

mod activity;
mod agent_chat;
mod agents;
mod assets;
mod chrome;
mod composer;
mod context;
mod context_bridge;
mod conversation;
mod coordinator;
mod execution;
mod gallery;
mod inspector;
mod layout;
mod notification;
mod permission;
mod projects;
mod questions;
mod session;
mod sessions;
mod settings;
mod spinner;
mod tasks;
mod team_bridge;
use agentor_desktop_model::contracts;
use agentor_diagnostics::{self as diagnostics, Mode};
use agentor_ui::{self as ui, theme};
mod saved_history;
mod workspace;

use gpui::{prelude::*, *};
use gpui_component::{Root, Theme, ThemeMode};
mod diagnostic_choice;
use std::{cell::OnceCell, env, path::PathBuf, rc::Rc};

type Recorder = Rc<OnceCell<diagnostics::Guard>>;

struct ActiveMode(Mode);
impl Global for ActiveMode {}

fn begin(mode: Mode, guard: &Recorder, cx: &mut App) {
    let mut active = Mode::Off;
    if mode != Mode::Off {
        if mode == Mode::Full {
            eprintln!("Warning: {}", diagnostics::preference::WARNING);
        }
        match diagnostics::directory().and_then(|dir| diagnostics::start(&dir, mode)) {
            Ok(recording) => {
                let _ = guard.set(recording);
                active = mode;
            }
            Err(error) => eprintln!("Could not start diagnostics: {error}"),
        }
    }
    cx.set_global(ActiveMode(active));
    diagnostics::info!(event = "run_started", mode = "desktop");
}

fn main() -> std::io::Result<()> {
    let mut args = env::args_os().skip(1);
    let mut arg = args.next();
    let flag = arg
        .as_deref()
        .and_then(|s| s.to_str())
        .and_then(|s| s.strip_prefix("--diagnostics="))
        .map(Mode::parse)
        .transpose()?;
    if flag.is_some() {
        arg = args.next();
    }
    if matches!(arg.as_ref().and_then(|a| a.to_str()), Some("--help" | "-h")) {
        println!(
            "Usage: agentor-desktop [--diagnostics=off|standard|full] [DIRECTORY | --gallery [ROWS]]\nOverrides the saved diagnostics mode for one launch. Full may store prompts, files, and secrets locally for this run."
        );
        return Ok(());
    }
    let gallery = arg.as_deref() == Some(std::ffi::OsStr::new("--gallery"));
    let rows = if gallery {
        args.next()
            .map(|arg| {
                arg.to_str()
                    .and_then(|s| s.parse::<usize>().ok())
                    .filter(|count| (1..=1_000_000).contains(count))
                    .ok_or_else(|| {
                        std::io::Error::new(
                            std::io::ErrorKind::InvalidInput,
                            "usage: --gallery [1..=1000000]",
                        )
                    })
            })
            .transpose()?
    } else {
        None
    };
    let directory = if gallery {
        None
    } else {
        arg.map(|p| PathBuf::from(p).canonicalize()).transpose()?
    };
    let mode = diagnostics::preference::resolve(flag, !gallery).unwrap_or_else(|error| {
        eprintln!("Diagnostics disabled: {error}");
        Some(Mode::Off)
    });
    let guard = Recorder::default();
    let startup = guard.clone();
    Application::new()
        .with_assets(assets::Assets)
        .run(move |cx| {
            if let Err(error) = cx.text_system().add_fonts(vec![
                std::borrow::Cow::Borrowed(include_bytes!("../fonts/ibmplexsans.ttf")),
                std::borrow::Cow::Borrowed(include_bytes!("../fonts/lilex.ttf")),
            ]) {
                eprintln!("Desktop fonts: {error}");
            }
            gpui_component::init(cx);
            settings::init(cx);
            execution::init(cx);
            Theme::change(ThemeMode::Dark, None, cx);
            let theme = Theme::global_mut(cx);
            theme.font_family = "IBM Plex Sans".into();
            theme.title_bar = rgb(theme::PANEL).into();
            theme.border = rgb(theme::EDGE).into();
            cx.on_window_closed(|cx| {
                if cx.windows().is_empty() {
                    cx.quit();
                }
            })
            .detach();
            if let Some(mode) = mode {
                begin(mode, &startup, cx);
            }
            if gallery {
                gallery::open(cx, rows);
            } else {
                open_workspace(directory, mode.is_none().then_some(startup), cx);
            }
        });
    diagnostics::info!(event = "run_finished", mode = "desktop");
    Ok(())
}

fn open_workspace(directory: Option<PathBuf>, prompt: Option<Recorder>, cx: &mut App) {
    let bounds = Bounds::centered(None, size(px(1440.), px(900.)), cx);
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        window_min_size: Some(size(px(780.), px(480.))),
        titlebar: Some(TitlebarOptions {
            title: Some("Agentor".into()),
            ..gpui_component::TitleBar::title_bar_options()
        }),
        ..Default::default()
    };
    if let Err(error) = cx.open_window(options, |window, cx| {
        if let Some(guard) = prompt {
            let view = cx.new(|_| diagnostic_choice::Choice::new(None, Ok(None)));
            window
                .subscribe(&view, cx, move |view, mode: &Mode, window, cx| {
                    if let Err(error) = diagnostics::preference::save(*mode) {
                        view.update(cx, |choice, cx| choice.confirm(Err(error), cx));
                        return;
                    }
                    begin(*mode, &guard, cx);
                    let folders =
                        cx.new(|cx| coordinator::Folders::new(directory.clone(), window, cx));
                    window.replace_root(cx, |window, cx| Root::new(folders, window, cx));
                })
                .detach();
            return cx.new(|cx| Root::new(view, window, cx));
        }
        let view = cx.new(|cx| coordinator::Folders::new(directory, window, cx));
        cx.new(|cx| Root::new(view, window, cx))
    }) {
        diagnostics::error!(event = "window_open_failed");
        eprintln!("Agentor: {error}");
        if cx.windows().is_empty() {
            cx.quit();
        }
    }
}
