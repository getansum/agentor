//! Window-level routing. Each folder retains its coordinator and runtime while hidden.
#[cfg(test)]
mod tests;

use super::*;
use agentor_desktop_model::sessions::Group;

pub(super) enum Navigation {
    Activate(PathBuf, Option<i64>),
    Delete(PathBuf, i64),
    Changed,
}
impl EventEmitter<Navigation> for Coordinator {}

pub struct Folders {
    hosts: Vec<Entity<Coordinator>>,
    active: usize,
    recent: Vec<PathBuf>,
}

impl Folders {
    pub fn new(directory: Option<PathBuf>, w: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut this = Self {
            hosts: Vec::new(),
            active: 0,
            recent: layout::recent()
                .into_iter()
                .filter(|p| p.is_dir())
                .collect(),
        };
        if let Some(path) = directory {
            this.activate(path, None, w, cx);
        }
        this
    }

    // A session number is only meaningful inside its own directory.
    fn activate(
        &mut self,
        path: PathBuf,
        number: Option<i64>,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.active = if let Some(i) = self.hosts.iter().position(|h| h.read(cx).directory == path)
        {
            i
        } else {
            let host = cx.new(|cx| connect(path, w, cx));
            cx.subscribe_in(&host, w, |this, _, event: &Navigation, w, cx| match event {
                Navigation::Activate(path, n) => this.activate(path.clone(), *n, w, cx),
                Navigation::Delete(path, n) => {
                    if let Some(host) = this.hosts.iter().find(|h| h.read(cx).directory == *path) {
                        host.update(cx, |host, cx| {
                            host.dispatch(Action::Delete(*n), Origin::Navigation, w, cx)
                        });
                    }
                }
                Navigation::Changed => this.refresh(cx),
            })
            .detach();
            self.hosts.push(host);
            self.hosts.len() - 1
        };
        if let Some(n) = number {
            self.hosts[self.active].update(cx, |host, cx| {
                host.shell(&workspace::Event::OpenSession(n), w, cx)
            });
        }
        self.refresh(cx);
        cx.notify();
    }

    fn refresh(&self, cx: &mut Context<Self>) {
        let groups = self
            .hosts
            .iter()
            .map(|host| {
                let host = host.read(cx);
                Group {
                    directory: host.directory.clone(),
                    label: host.view.read(cx).panel.project.clone(),
                    entries: host.state.entries.clone(),
                }
            })
            .collect();
        let sessions = self.hosts[self.active]
            .read(cx)
            .view
            .read(cx)
            .sessions
            .clone();
        sessions.update(cx, |s, cx| s.set_groups(groups, cx));
    }
}

impl Render for Folders {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if let Some(host) = self.hosts.get(self.active) {
            return div().size_full().child(host.clone());
        }
        use crate::theme::*;
        let mut welcome = div()
            .size_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_3()
            .bg(rgb(PANEL))
            .text_color(rgb(MUTED))
            .child(heading().child("Agentor"))
            .child(
                div()
                    .id("open-folder")
                    .cursor_pointer()
                    .p_3()
                    .rounded_md()
                    .bg(rgb(RAISED))
                    .text_color(rgb(ACCENT))
                    .child("Open folder")
                    .on_click(cx.listener(|_, _, w, cx| pick(w, cx))),
            );
        for (i, path) in self.recent.iter().take(6).enumerate() {
            let path = path.clone();
            welcome = welcome.child(
                div()
                    .id(("folder", i))
                    .cursor_pointer()
                    .child(
                        path.file_name()
                            .unwrap_or(path.as_os_str())
                            .to_string_lossy()
                            .into_owned(),
                    )
                    .on_click(
                        cx.listener(move |this, _, w, cx| this.activate(path.clone(), None, w, cx)),
                    ),
            );
        }
        welcome
    }
}
fn pick(w: &mut Window, cx: &mut Context<Folders>) {
    let paths = cx.prompt_for_paths(PathPromptOptions {
        files: false,
        directories: true,
        multiple: true,
        prompt: None,
    });
    cx.spawn_in(w, async move |this, cx| {
        if let Ok(Ok(Some(paths))) = paths.await {
            let _ = this.update_in(cx, |this, w, cx| {
                for path in paths {
                    if let Ok(path) = path.canonicalize() {
                        this.activate(path, None, w, cx);
                    }
                }
            });
        }
    })
    .detach();
}
