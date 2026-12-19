#![cfg_attr(all(windows, not(test)), windows_subsystem = "windows")]

mod activity;
mod agents;
mod chrome;
mod commands;
mod composer;
mod context;
mod context_bridge;
mod conversation;
mod coordinator;
mod gallery;
mod inspector;
mod layout;
mod notification;
mod permission;
mod questions;
mod session;
mod sessions;
mod settings;
mod spinner;
mod tasks;
mod team_bridge;
use agentor_desktop_model::contracts;
use agentor_ui::{self as ui, theme};
mod saved_history;
mod workspace;

use gpui::{prelude::*, *};
use gpui_component::{Root, Theme, ThemeMode};
use std::{env, path::PathBuf};

fn main() -> std::io::Result<()> {
    let mut args = env::args_os().skip(1);
    let arg = args.next();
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
    let history = if arg.as_deref() == Some(std::ffi::OsStr::new("--history")) {
        let invalid = || {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "usage: --history <project> <session-number>",
            )
        };
        let path = PathBuf::from(args.next().ok_or_else(invalid)?).canonicalize()?;
        let number = args
            .next()
            .and_then(|n| n.to_str()?.parse::<i64>().ok())
            .filter(|n| *n > 0)
            .ok_or_else(invalid)?;
        Some((path, number))
    } else {
        None
    };
    let directory = if gallery || history.is_some() {
        None
    } else {
        arg.map(|p| PathBuf::from(p).canonicalize()).transpose()?
    };
    Application::new()
        .with_assets(gpui_component_assets::Assets)
        .run(move |cx| {
            if let Err(error) = cx.text_system().add_fonts(vec![
                std::borrow::Cow::Borrowed(include_bytes!("../fonts/ibmplexsans.ttf")),
                std::borrow::Cow::Borrowed(include_bytes!("../fonts/lilex.ttf")),
            ]) {
                eprintln!("Desktop fonts: {error}");
            }
            gpui_component::init(cx);
            commands::init(cx);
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
            if gallery {
                gallery::open(cx, rows);
            } else if let Some((directory, number)) = history {
                saved_history::open(directory, number, cx);
            } else {
                open_workspace(directory, cx);
            }
        });
    Ok(())
}

fn open_workspace(directory: Option<PathBuf>, cx: &mut App) {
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
        let view = cx.new(|cx| coordinator::Folders::new(directory, window, cx));
        cx.new(|cx| Root::new(view, window, cx))
    }) {
        eprintln!("Agentor: {error}");
        if cx.windows().is_empty() {
            cx.quit();
        }
    }
}
