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
mod decision_card;
mod gallery;
mod inspector;
mod layout;
mod notification;
mod permission;
mod projects;
mod questions;
mod session;
mod sessions;
mod setup;
mod shell_environment;
mod spinner;
mod startup;
mod tasks;
mod team_bridge;
use agentor_desktop_model::contracts;
use agentor_diagnostics as diagnostics;
use agentor_ui::{self as ui, theme};
mod workspace;

use gpui::*;
use gpui_component::{Theme, ThemeMode};
use std::{env, path::PathBuf};

fn main() -> std::io::Result<()> {
    let mut args = env::args_os().skip(1);
    let arg = args.next();
    if matches!(arg.as_ref().and_then(|a| a.to_str()), Some("--help" | "-h")) {
        println!("Usage: agentor-desktop [DIRECTORY | --gallery [ROWS]]");
        return Ok(());
    }
    let gallery = arg.as_deref() == Some(std::ffi::OsStr::new("--gallery"));
    if !gallery {
        shell_environment::initialize();
    }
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
    // Recording never decides whether the application runs. The gallery shows
    // fixtures, so there is nothing to record.
    let _recording = (!gallery)
        .then(|| diagnostics::directory().and_then(|dir| diagnostics::start(&dir)))
        .transpose()
        .inspect_err(|error| eprintln!("Could not start diagnostics: {error}"));
    diagnostics::info!(event = "run_started", mode = "desktop");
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
            composer::init(cx);
            Theme::change(ThemeMode::Dark, None, cx);
            let theme = Theme::global_mut(cx);
            theme.font_family = "IBM Plex Sans".into();
            // Root paints the theme background below every workspace view.
            if !gallery {
                theme.background = theme::window_bg();
                theme.title_bar = theme::canvas_bg();
            }
            theme.border = theme::edge_color();
            cx.on_window_closed(|cx| {
                if cx.windows().is_empty() {
                    cx.quit();
                }
            })
            .detach();
            if gallery {
                gallery::open(cx, rows);
            } else {
                open_workspace(directory, cx);
            }
        });
    diagnostics::info!(event = "run_finished", mode = "desktop");
    Ok(())
}

#[cfg(target_os = "macos")]
mod backdrop;

fn open_workspace(directory: Option<PathBuf>, cx: &mut App) {
    let bounds = Bounds::centered(None, size(px(1440.), px(900.)), cx);
    let mut options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        window_min_size: Some(size(px(780.), px(480.))),
        titlebar: Some(TitlebarOptions {
            title: Some("Agentor".into()),
            ..gpui_component::TitleBar::title_bar_options()
        }),
        ..Default::default()
    };
    if theme::GLASS {
        options.window_background = if cfg!(target_os = "macos") {
            gpui::WindowBackgroundAppearance::Transparent
        } else {
            gpui::WindowBackgroundAppearance::Blurred
        };
    }
    if let Err(error) = cx.open_window(options, |window, cx| {
        #[cfg(target_os = "macos")]
        if theme::GLASS && !backdrop::install(window) {
            Theme::global_mut(cx).background = gpui::rgb(theme::PANEL).into();
        }
        startup::root(directory, window, cx)
    }) {
        diagnostics::error!(event = "window_open_failed");
        eprintln!("Agentor: {error}");
        if cx.windows().is_empty() {
            cx.quit();
        }
    }
}
