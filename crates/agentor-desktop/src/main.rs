mod activity;
mod agents;
mod chrome;
mod composer;
mod context;
mod context_bridge;
mod conversation;
mod coordinator;
mod gallery;
mod inspector;
mod layout;
mod permission;
mod questions;
mod session;
mod sessions;
mod tasks;
mod team_bridge;
use agentor_desktop_model::contracts;
use agentor_ui::{self as ui, theme};
mod workspace;

use gpui::{prelude::*, *};
use gpui_component::{Root, Theme, ThemeMode};
use std::{env, path::PathBuf};

fn main() -> std::io::Result<()> {
    let arg = env::args_os().nth(1);
    let gallery = arg.as_deref() == Some(std::ffi::OsStr::new("--gallery"));
    let directory = if gallery {
        None
    } else {
        Some(PathBuf::from(arg.unwrap_or_else(|| ".".into())).canonicalize()?)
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
            match directory {
                Some(directory) => open_project(directory, cx),
                None => gallery::open(cx),
            }
        });
    Ok(())
}

fn open_project(directory: PathBuf, cx: &mut App) {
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
        let view = cx.new(|cx| coordinator::connect(directory, window, cx));
        cx.new(|cx| Root::new(view, window, cx))
    }) {
        eprintln!("Agentor: {error}");
        if cx.windows().is_empty() {
            cx.quit();
        }
    }
}
