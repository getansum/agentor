//! Window-level routing. Each folder retains its coordinator and runtime while hidden.
#[cfg(test)]
mod tests;

use super::*;
use crate::projects::{self, Registry};
use agentor_desktop_model::sessions::Group;
use agentor_runtime::application::{
    EnvironmentError, EnvironmentRoot, WorkspaceTrustDecision, set_workspace_trust,
    user_environment, workspace_trust,
};
use agentor_runtime::interactive::LaunchSession;

pub(super) enum Navigation {
    Add(PathBuf),
    RemoveFolder(PathBuf),
    NewSession(PathBuf),
    OpenSaved(PathBuf, i64),
    Delete(PathBuf, i64),
    Rename(PathBuf, i64, String),
    RenameDone(Option<String>),
    Changed,
    FocusChanged,
    RestoreFailed(String),
}
impl EventEmitter<Navigation> for Coordinator {}

pub struct Folders {
    hosts: Vec<Entity<Coordinator>>,
    active: Option<usize>,
    restore_focus: bool,
    saved: Vec<Group>,
    registry_dir: Option<PathBuf>,
    registry_write: bool,
    removed_during_restore: Option<std::collections::HashSet<PathBuf>>,
    empty: Entity<Coordinator>,
    renames: std::collections::HashMap<EntityId, Entity<Coordinator>>,
}

impl Folders {
    pub fn new(directory: Option<PathBuf>, w: &mut Window, cx: &mut Context<Self>) -> Self {
        let directory_result = layout::directory();
        let mut this = Self::empty(directory_result.as_ref().ok().cloned(), w, cx);
        this.restore_focus = directory.is_none();
        if let Some(path) = directory {
            this.add(&this.empty.clone(), path, w, cx);
        }
        match directory_result {
            Ok(dir) => this.restore(dir, user_environment, w, cx),
            Err(error) => Self::error(&this.empty, error.to_string(), w, cx),
        }
        this
    }

    fn empty(registry_dir: Option<PathBuf>, w: &mut Window, cx: &mut Context<Self>) -> Self {
        let empty = cx.new(|cx| Coordinator::bind(PathBuf::new(), Layout::default(), None, w, cx));
        Self::subscribe(&empty, w, cx);
        Self {
            hosts: Vec::new(),
            active: None,
            restore_focus: true,
            saved: Vec::new(),
            registry_dir,
            registry_write: false,
            removed_during_restore: None,
            empty,
            renames: Default::default(),
        }
    }

    /// `environment` opens the store of saved sessions, off the UI thread.
    fn restore(
        &mut self,
        dir: PathBuf,
        environment: impl FnOnce() -> Result<EnvironmentRoot, EnvironmentError> + Send + 'static,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.removed_during_restore = Some(Default::default());
        let scan = cx.background_spawn(async move {
            let environment = environment()?;
            let registry = Registry::open(&dir)?;
            let groups = registry
                .folders()?
                .into_iter()
                .map(|directory| projects::group(&environment, directory))
                .collect::<Vec<_>>();
            Ok::<_, Box<dyn std::error::Error + Send + Sync>>((groups, registry.focus()?))
        });
        cx.spawn_in(w, async move |folders, cx| {
            let result = scan.await;
            let _ = folders.update_in(cx, |folders, w, cx| {
                let removed = folders.removed_during_restore.take().unwrap_or_default();
                match result {
                    Ok((mut groups, focus)) => {
                        groups.retain(|group| !removed.contains(&group.directory));
                        let focus = focus.filter(|focus| {
                            groups.iter().any(|group| {
                                group.directory == focus.directory
                                    && group
                                        .entries
                                        .iter()
                                        .any(|entry| entry.number == focus.number)
                            })
                        });
                        folders.merge(groups, cx);
                        if folders.restore_focus
                            && folders.active.is_none()
                            && !folders.registry_write
                            && let Some(focus) = focus
                        {
                            folders.open_restored(
                                focus.directory,
                                focus.number,
                                focus.session_id,
                                w,
                                cx,
                            );
                        }
                    }
                    Err(error) => Self::error(folders.active_host(), error.to_string(), w, cx),
                }
            });
        })
        .detach();
    }

    fn merge(&mut self, groups: Vec<Group>, cx: &mut Context<Self>) {
        for group in groups {
            if let Some(known) = self
                .saved
                .iter_mut()
                .find(|known| known.directory == group.directory)
            {
                *known = group;
            } else {
                self.saved.push(group);
            }
        }
        self.refresh(cx);
    }

    fn add(
        &mut self,
        source: &Entity<Coordinator>,
        path: PathBuf,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(dir) = self.begin_registry_write(source, w, cx) else {
            return;
        };
        let register = cx.background_spawn(async move {
            let path = projects::canonical_added(&path)?;
            Registry::open(&dir)
                .and_then(|db| db.register(&path))
                .map_err(|error| error.to_string())?;
            let environment = user_environment().map_err(|error| error.to_string())?;
            Ok::<_, String>(projects::group(&environment, path))
        });
        cx.spawn_in(w, async move |folders, cx| {
            let result = register.await;
            let _ = folders.update_in(cx, |folders, w, cx| {
                folders.registry_write = false;
                match result {
                    Ok(group) => {
                        let path = group.directory.clone();
                        if let Some(previous) = folders
                            .saved
                            .iter_mut()
                            .find(|saved| saved.directory == path)
                        {
                            *previous = group;
                        } else {
                            folders.saved.push(group);
                        }
                        folders.new_session(path, w, cx);
                    }
                    Err(error) => Self::error(folders.active_host(), error, w, cx),
                }
            });
        })
        .detach();
    }

    fn begin_registry_write(
        &mut self,
        source: &Entity<Coordinator>,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<PathBuf> {
        if self.registry_write {
            Self::error(source, "Another folder change is pending.".into(), w, cx);
            return None;
        }
        let Some(dir) = self.registry_dir.clone() else {
            Self::error(source, "Desktop registry is unavailable".into(), w, cx);
            return None;
        };
        self.registry_write = true;
        Some(dir)
    }

    fn remove(
        &mut self,
        source: &Entity<Coordinator>,
        path: PathBuf,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(dir) = self.begin_registry_write(source, w, cx) else {
            return;
        };
        let unregister = cx.background_spawn(async move {
            Registry::open(&dir)?.unregister(&path)?;
            Ok::<_, Box<dyn std::error::Error + Send + Sync>>(path)
        });
        cx.spawn_in(w, async move |folders, cx| {
            let result = unregister.await;
            let _ = folders.update_in(cx, |folders, w, cx| {
                folders.registry_write = false;
                match result {
                    Ok(path) => folders.detach_folder(path, w, cx),
                    Err(error) => Self::error(folders.active_host(), error.to_string(), w, cx),
                }
            });
        })
        .detach();
    }

    fn detach_folder(&mut self, path: PathBuf, w: &mut Window, cx: &mut Context<Self>) {
        self.saved.retain(|group| group.directory != path);
        if let Some(removed) = &mut self.removed_during_restore {
            removed.insert(path.clone());
        }
        self.detach_host(&path, w, cx);
    }

    fn detach_host(&mut self, path: &std::path::Path, w: &mut Window, cx: &mut Context<Self>) {
        if let Some(index) = self
            .hosts
            .iter()
            .position(|host| host.read(cx).directory == path)
        {
            let removed = self.hosts.remove(index);
            self.active = match self.active {
                Some(active) if active == index => None,
                Some(active) if active > index => Some(active - 1),
                active => active,
            };
            let id = removed.entity_id();
            let requester = self.renames.remove(&id);
            self.renames
                .retain(|_, requester| requester.entity_id() != id);
            if let Some(requester) = requester {
                requester.update(cx, |host, cx| {
                    host.remote_rename_pending = false;
                    host.notice = Some("The folder was removed before renaming completed.".into());
                    host.sync(Some(false), w, cx);
                });
            }
        }
        self.refresh(cx);
        cx.notify();
    }

    fn error(host: &Entity<Coordinator>, error: String, w: &mut Window, cx: &mut Context<Self>) {
        host.update(cx, |host, cx| {
            host.notice = Some(error);
            host.sync(Some(false), w, cx);
        });
    }

    fn subscribe(host: &Entity<Coordinator>, w: &mut Window, cx: &mut Context<Self>) {
        cx.subscribe_in(
            host,
            w,
            |this, source, event: &Navigation, w, cx| match event {
                Navigation::Add(path) => this.add(source, path.clone(), w, cx),
                Navigation::RemoveFolder(path) => this.remove(source, path.clone(), w, cx),
                Navigation::NewSession(path) => this.new_session(path.clone(), w, cx),
                Navigation::OpenSaved(path, n) => this.open_saved(path.clone(), *n, w, cx),
                Navigation::Delete(path, n) => {
                    let (_, host, _) = this.host(path.clone(), LaunchSession::Default, w, cx);
                    host.update(cx, |host, cx| {
                        host.dispatch(Action::Delete(*n), Origin::Navigation, w, cx)
                    });
                }
                Navigation::Rename(path, n, title) => {
                    let (_, target, _) = this.host(path.clone(), LaunchSession::Default, w, cx);
                    let error = {
                        let result = target.update(cx, |host, cx| {
                            if host.delivery.pending() {
                                return Err("Another session action is pending.".into());
                            }
                            host.dispatch(
                                Action::Rename(*n, title.clone()),
                                Origin::RemoteRename,
                                w,
                                cx,
                            );
                            if host.delivery.pending() {
                                Ok(())
                            } else {
                                Err(host
                                    .notice
                                    .clone()
                                    .unwrap_or_else(|| "Session is unavailable.".into()))
                            }
                        });
                        match result {
                            Ok(()) => {
                                source.update(cx, |host, cx| {
                                    host.remote_rename_pending = true;
                                    host.sync(None, w, cx);
                                });
                                this.renames.insert(target.entity_id(), source.clone());
                                return;
                            }
                            Err(error) => error,
                        }
                    };
                    source.update(cx, |host, cx| {
                        host.notice = Some(error);
                        host.sync(Some(false), w, cx);
                    });
                }
                Navigation::RenameDone(error) => {
                    if let Some(requester) = this.renames.remove(&source.entity_id()) {
                        requester.update(cx, |host, cx| {
                            host.remote_rename_pending = false;
                            host.notice = error.clone();
                            host.sync(Some(error.is_none()), w, cx);
                        });
                    }
                }
                Navigation::Changed => this.refresh(cx),
                Navigation::FocusChanged if this.active_host() == source => {
                    source.update(cx, |host, cx| host.focus_composer(w, cx));
                    this.remember_focus(cx);
                }
                Navigation::FocusChanged => {}
                Navigation::RestoreFailed(error) => {
                    let was_active = this.active_host() == source;
                    this.detach_host(&source.read(cx).directory.clone(), w, cx);
                    if was_active {
                        Self::error(
                            this.active_host(),
                            format!("Could not reopen the previous session: {error}"),
                            w,
                            cx,
                        );
                    }
                }
            },
        )
        .detach();
    }

    fn new_session(&mut self, path: PathBuf, w: &mut Window, cx: &mut Context<Self>) {
        self.with_trust(path.clone(), w, cx, move |folders, w, cx| {
            folders.launch_new_session(path, w, cx)
        });
    }

    fn launch_new_session(&mut self, path: PathBuf, w: &mut Window, cx: &mut Context<Self>) {
        // Launch directly into the new session; don't create an implicit default first.
        let (index, host, started) = self.host(path, LaunchSession::New(String::new()), w, cx);
        host.update(cx, |host, cx| {
            host.set_active_agent(None, cx);
            if !started {
                host.dispatch(Action::Create(String::new()), Origin::Navigation, w, cx);
            }
        });
        self.show(index, cx);
    }

    // A session number is only meaningful inside its own directory.
    fn open_saved(&mut self, path: PathBuf, number: i64, w: &mut Window, cx: &mut Context<Self>) {
        self.with_trust(path.clone(), w, cx, move |folders, w, cx| {
            folders.launch_saved(path, number, w, cx)
        });
    }

    fn launch_saved(&mut self, path: PathBuf, number: i64, w: &mut Window, cx: &mut Context<Self>) {
        let (index, host, started) = self.host(path, LaunchSession::Resume(number), w, cx);
        if !started {
            host.update(cx, |host, cx| {
                use crate::sessions::Event;
                let event = if host.state.current == Some(number) {
                    Event::ShowMain
                } else {
                    Event::Switch(number)
                };
                host.navigate(event, w, cx);
            });
        }
        self.show(index, cx);
    }

    fn open_restored(
        &mut self,
        path: PathBuf,
        number: i64,
        id: String,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.with_trust(path.clone(), w, cx, move |folders, w, cx| {
            folders.launch_restored(path, number, id, w, cx)
        });
    }

    fn launch_restored(
        &mut self,
        path: PathBuf,
        number: i64,
        id: String,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (index, _, _) = self.host(path, LaunchSession::Restore { number, id }, w, cx);
        self.show(index, cx);
    }

    /// Asks for workspace trust the first time a folder is opened, records the
    /// answer in the launcher trust store and then runs `open`. A saved decision
    /// opens the folder right away; an unreadable store leaves the choice to the
    /// launch path, which reports its own error.
    fn with_trust(
        &mut self,
        path: PathBuf,
        w: &mut Window,
        cx: &mut Context<Self>,
        open: impl FnOnce(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    ) {
        let Some(dir) = self.registry_dir.clone() else {
            open(self, w, cx);
            return;
        };
        let Ok(root) = projects::canonical_project(&path) else {
            // The launch path reports the same resolution error.
            open(self, w, cx);
            return;
        };
        let database = dir.join("trust.sqlite3");
        if !matches!(
            workspace_trust(&root, &database),
            Ok(agentor_runtime::WorkspaceTrust::Undecided)
        ) {
            open(self, w, cx);
            return;
        }
        let answer = w.prompt(
            PromptLevel::Warning,
            "Trust this folder?",
            Some(&format!(
                "{}\nGit filters, configured services and coding workers may execute project code here. Desktop remembers the choice for this folder.",
                root.display()
            )),
            &["Don't Trust", "Trust"],
            cx,
        );
        cx.spawn_in(w, async move |folders, cx| {
            let decision = match answer.await {
                Ok(1) => WorkspaceTrustDecision::Trusted,
                Ok(0) => WorkspaceTrustDecision::Untrusted,
                _ => return,
            };
            let _ = folders.update_in(cx, |folders, w, cx| {
                if let Some(parent) = database.parent().filter(|p| !p.as_os_str().is_empty())
                    && let Err(error) = std::fs::create_dir_all(parent)
                {
                    Self::error(folders.active_host(), error.to_string(), w, cx);
                    return;
                }
                if let Err(error) = set_workspace_trust(&root, &database, decision) {
                    // The session still opens with the undecided, restricted default.
                    Self::error(folders.active_host(), error.to_string(), w, cx);
                }
                open(folders, w, cx);
            });
        })
        .detach();
    }

    fn show(&mut self, index: usize, cx: &mut Context<Self>) {
        let previous = self.active_host().read(cx).view.read(cx).sessions.clone();
        self.active = Some(index);
        self.refresh(cx);
        let current = self.active_host().read(cx).view.read(cx).sessions.clone();
        if current != previous {
            current
                .read(cx)
                .scroll_catalogue_to(previous.read(cx).catalogue_offset());
        }
        self.remember_focus(cx);
        cx.notify();
    }

    fn remember_focus(&self, cx: &App) {
        let Some(dir) = &self.registry_dir else {
            return;
        };
        let host = self.active_host().read(cx);
        if host.delivery.pending() {
            return;
        }
        let Some(number) = host.state.current else {
            return;
        };
        // A preview has no live session yet: its focus is saved once it opens.
        let Some(session_id) = host
            .state
            .view
            .as_ref()
            .and_then(|view| view.state.session_id.clone())
        else {
            return;
        };
        let focus = projects::Focus {
            directory: host.directory.clone(),
            number,
            session_id,
        };
        if let Err(error) = Registry::remember_focus(dir, &focus) {
            agentor_diagnostics::warn!(event = "desktop_focus_not_saved", %error);
        }
    }

    fn host(
        &mut self,
        path: PathBuf,
        selection: LaunchSession,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) -> (usize, Entity<Coordinator>, bool) {
        // Hosts are keyed by the canonical project root, so a folder reached
        // through a symlinked or non-canonical path reuses its open host.
        let path = projects::canonical_project(&path).unwrap_or(path);
        if let Some((index, host)) = self
            .hosts
            .iter()
            .enumerate()
            .find(|(_, h)| h.read(cx).directory == path)
        {
            return (index, host.clone(), false);
        }
        let host = cx.new(|cx| connect(path, selection, w, cx));
        Self::subscribe(&host, w, cx);
        self.hosts.push(host.clone());
        (self.hosts.len() - 1, host, true)
    }

    fn refresh(&self, cx: &mut Context<Self>) {
        let active = self.active_host();
        let mut groups = self.saved.clone();
        for host in &self.hosts {
            let host = host.read(cx);
            let group = groups
                .iter_mut()
                .find(|group| group.directory == host.directory);
            // Keep the scanned catalogue until the live host delivers a successful snapshot.
            if host.state.current.is_none() && group.is_some() {
                continue;
            }
            let live = Group {
                directory: host.directory.clone(),
                label: host.view.read(cx).panel.project.clone(),
                entries: host.state.entries.clone(),
            };
            match group {
                Some(group) => *group = live,
                None => groups.push(live),
            }
        }
        let sessions = active.read(cx).view.read(cx).sessions.clone();
        sessions.update(cx, |s, cx| s.set_groups(groups, cx));
    }
}

impl Folders {
    fn active_host(&self) -> &Entity<Coordinator> {
        self.active
            .and_then(|index| self.hosts.get(index))
            .unwrap_or(&self.empty)
    }
}

impl Render for Folders {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div().size_full().child(self.active_host().clone())
    }
}
