//! One worker owns project focus. Turn receipts live independently of that focus.
use agentor_protocol::{
    AnswerQuestion, QuestionAnswer, SessionCommand, SessionPhase, SessionSnapshot,
};
use agentor_runtime::{
    BootstrapOptions, SessionHandle, application::SessionServices, interactive::InteractiveSessions,
};
use std::{
    collections::HashMap,
    env,
    error::Error,
    path::{Path, PathBuf},
};
use tokio::sync::{mpsc, oneshot, watch};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

use crate::contracts::{Attachment, Entry};

pub enum Action {
    Agent(agentor_desktop_model::agents::Event),
    Answer(agentor_protocol::AnswerQuestion),
    Send(String, Vec<Attachment>),
    Model(Option<String>),
    Profile(Option<String>),
    Stop,
    Switch(i64),
    Create(String, bool),
    Rename(String),
    Delete(i64),
    Refresh,
    Resolve(
        agentor_protocol::PermissionRequestId,
        agentor_protocol::PermissionResponse,
    ),
}

#[derive(Clone, Default)]
pub struct State {
    pub snapshot: Option<SessionSnapshot>,
    pub agents: agentor_desktop_model::agents::Props,
    pub activity: agentor_desktop_model::activity::Activity,
    pub context: agentor_desktop_model::context::Props,
    pub busy: bool,
    pub error: Option<String>,
    pub current: Option<i64>,
    pub entries: Vec<Entry>,
    pub ack: u64,
    pub mode: String,
    pub model: Option<String>,
    pub profile: Option<String>,
    pub models: Vec<String>,
    pub profiles: Vec<String>,
    pub requests: Vec<agentor_protocol::PermissionRequest>,
}

pub fn connect(directory: PathBuf) -> (mpsc::Sender<Action>, watch::Receiver<State>) {
    let (tx, rx) = mpsc::channel(1);
    let (updates, state) = watch::channel(State::default());
    std::thread::spawn(move || {
        let run = || -> Result<()> {
            tokio::runtime::Runtime::new()?.block_on(async {
                let project = Project::open(&directory, env::home_dir().as_deref())?;
                project.serve(rx, &updates).await
            })
        };
        if let Err(error) = run() {
            updates.send_replace(State {
                error: Some(error.to_string()),
                ..State::default()
            });
        }
    });
    (tx, state)
}

fn command(phase: &SessionPhase, text: String) -> SessionCommand {
    match phase {
        SessionPhase::WaitingForAnswer(question) => SessionCommand::Answer(AnswerQuestion {
            question_id: question.id,
            answer: QuestionAnswer::Text(text),
        }),
        _ => SessionCommand::Send(text),
    }
}

enum Notice {
    Tool(i64, agentor_protocol::SessionEventKind),
    Progress,
    Finished(i64, Option<String>),
}

struct Project {
    activity: HashMap<i64, agentor_desktop_model::activity::Activity>,
    sessions: InteractiveSessions,
    media: agentor_runtime::media::MediaStore,
    current: SessionHandle,
    turns: HashMap<i64, Option<oneshot::Sender<()>>>,
    errors: HashMap<i64, String>,
    state: State,
}

impl Project {
    fn open(directory: &Path, home: Option<&Path>) -> Result<Self> {
        let (policy, _) =
            agentor_runtime::application::interactive_policy(directory, home, false, None, false)?;
        let (sessions, view) = InteractiveSessions::open_with_delegation(
            BootstrapOptions {
                directory,
                home,
                config_path: None,
                profile: None,
                policy,
            },
            SessionServices::default(),
            None,
            policy.workspace_trust() != agentor_runtime::WorkspaceTrust::Untrusted,
        )?;
        let mut project = Self {
            sessions,
            media: agentor_runtime::media::MediaStore::new(view.workspace.root()),
            current: view.session,
            activity: HashMap::new(),
            turns: HashMap::new(),
            errors: HashMap::new(),
            state: State::default(),
        };
        project.refresh()?;
        Ok(project)
    }

    fn refresh(&mut self) -> Result<()> {
        self.sessions.update_models(false);
        self.state.models = self.sessions.models().map(str::to_owned).collect();
        self.state.profiles = self.sessions.profiles().map(str::to_owned).collect();
        self.state.entries = self
            .sessions
            .list()?
            .into_iter()
            .map(|entry| Entry {
                number: entry.number,
                title: entry.title,
                busy: false,
                waiting: false,
            })
            .collect();
        Ok(())
    }

    fn publish(&mut self, updates: &watch::Sender<State>) {
        let current = self.sessions.current().number;
        if self.state.current != Some(current) {
            self.state.agents = Default::default();
        }
        self.state.current = Some(current);
        crate::team_bridge::refresh(&self.current, &mut self.state.agents);
        self.state.context = crate::context_bridge::report(&self.current);
        self.state.mode = self
            .current
            .permission_policy()
            .map(|p| format!("{:?}", p.mode()))
            .unwrap_or_else(|_| "—".into());
        self.state.model = self.sessions.model().map(str::to_owned);
        self.state.profile = self.sessions.profile().map(str::to_owned);
        self.state.busy = self.turns.contains_key(&current);
        self.state.error = self.errors.get(&current).cloned();
        let snapshot = self.current.snapshot();
        let mut waiting = HashMap::new();
        for (number, session) in self.sessions.background_sessions() {
            waiting.insert(
                number,
                matches!(session.phase(), SessionPhase::WaitingForAnswer(_)),
            );
        }
        waiting.insert(
            current,
            matches!(snapshot.phase, SessionPhase::WaitingForAnswer(_)),
        );
        for entry in &mut self.state.entries {
            entry.busy = self.turns.contains_key(&entry.number);
            entry.waiting = waiting.get(&entry.number).copied().unwrap_or(false);
        }
        let mut state = self.state.clone();
        state.activity = self.activity.get(&current).cloned().unwrap_or_default();
        state.activity.active.clone_from(&snapshot.active_tool);
        state.snapshot = Some(snapshot);
        updates.send_replace(state);
    }

    async fn handle(&mut self, action: Action, notices: &mpsc::Sender<Notice>) -> Result<()> {
        let number = self.sessions.current().number;
        match action {
            Action::Model(model) => {
                self.current = self.sessions.change_model(model.as_deref()).await?.session
            }
            Action::Profile(profile) => {
                self.current = self
                    .sessions
                    .change_profile(profile.as_deref())
                    .await?
                    .session
            }
            Action::Agent(event) => {
                return crate::team_bridge::handle(&self.current, &mut self.state.agents, event)
                    .await;
            }
            Action::Send(..) | Action::Answer(_) => {
                if self.turns.contains_key(&number) {
                    return Err("Session is busy".into());
                }
                let mut events = self.current.updates();
                let phase = self.current.phase();
                let request = match action {
                    Action::Answer(answer) => SessionCommand::Answer(answer),
                    Action::Send(text, attachments) => {
                        if attachments.is_empty() {
                            command(&phase, text)
                        } else {
                            if matches!(phase, SessionPhase::WaitingForAnswer(_)) {
                                return Err("Answer the question without attachments".into());
                            }
                            let images = attachments
                                .iter()
                                .map(|attachment| match attachment {
                                    Attachment::File(path) => self.media.import(path),
                                    Attachment::Clipboard(bytes) => self.media.store(bytes),
                                })
                                .collect::<std::io::Result<Vec<_>>>()?;
                            SessionCommand::SendImages { text, images }
                        }
                    }
                    _ => unreachable!(),
                };
                let mut turn = self.current.try_submit(request)?;
                let (stop, mut cancelled) = oneshot::channel();
                self.turns.insert(number, Some(stop));
                let notices = notices.clone();
                tokio::spawn(async move {
                    let result = loop {
                        tokio::select! {
                            result = turn.wait_mut() => break result,
                            _ = &mut cancelled => { turn.cancel(); break turn.wait().await; }
                            Some(update) = events.recv() => {
                                use agentor_protocol::{SessionEventKind as Kind, SessionUpdate};
                                if let SessionUpdate::Event(event)=update && matches!(event.kind,Kind::ToolStarted(_)|Kind::ToolFinished{..}){
                                    let _=notices.send(Notice::Tool(number,event.kind)).await;
                                }else{let _=notices.try_send(Notice::Progress);}
                            }
                        }
                    };
                    let _ = notices
                        .send(Notice::Finished(
                            number,
                            result.err().map(|e| e.to_string()),
                        ))
                        .await;
                });
                return Ok(());
            }
            Action::Stop => {
                if let Some(stop) = self.turns.get_mut(&number).and_then(Option::take) {
                    let _ = stop.send(());
                }
                return Ok(());
            }
            Action::Switch(target) => self.current = self.sessions.switch(target)?.session,
            Action::Create(title, fork) => {
                self.current = self.sessions.create(&title, fork)?.session
            }
            Action::Rename(title) => self.sessions.rename(&title)?,
            Action::Delete(target) => {
                if self.turns.contains_key(&target) {
                    return Err("Session is busy".into());
                }
                self.sessions.delete(target)?;
                self.errors.remove(&target);
            }
            Action::Resolve(id, response) => {
                self.current.permissions().resolve(id, response)?;
                return Ok(());
            }
            Action::Refresh => {}
        }
        self.refresh()
    }

    async fn serve(
        mut self,
        mut actions: mpsc::Receiver<Action>,
        updates: &watch::Sender<State>,
    ) -> Result<()> {
        // Progress is coalesced; completions always reach the owner before a new turn.
        let (tx, mut rx) = mpsc::channel(1);
        let mut permissions = self.current.permissions().subscribe();
        self.state.requests = permissions.snapshot();
        self.publish(updates);
        loop {
            tokio::select! {
                Some(requests) = permissions.changed()=> self.state.requests=requests,
                action = actions.recv() => {
                    let Some(action) = action else { break };
                    self.errors.remove(&self.sessions.current().number);
                    if let Err(error) = self.handle(action, &tx).await {
                        self.errors.insert(self.sessions.current().number, error.to_string());
                    }
                    self.state.ack += 1;
                }
                Some(notice) = rx.recv() => {
                    if let Notice::Tool(number,event)=notice {
                        self.activity.entry(number).or_default().record(event);
                    }else if let Notice::Finished(number, error) = notice {
                        self.turns.remove(&number);
                        // The model may have renamed a foreground or background session.
                        if let Err(error) = self.refresh() {
                            self.errors.insert(number, error.to_string());
                        }
                        if let Some(error) = error {
                            self.errors.insert(number, error);
                        }
                    }
                }
            }
            self.publish(updates);
        }
        for stop in self.turns.values_mut().filter_map(Option::take) {
            let _ = stop.send(());
        }
        while !self.turns.is_empty() {
            if let Some(Notice::Finished(number, _)) = rx.recv().await {
                self.turns.remove(&number);
            }
        }
        for session in self.sessions.open_sessions() {
            session.runtime().close_session(&session)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentor_protocol::{Question, QuestionId};

    #[tokio::test]
    async fn shared_catalog_keeps_cli_mode_and_restores_focus() -> Result<()> {
        let server = std::net::TcpListener::bind("127.0.0.1:0")?;
        let address = server.local_addr()?;
        let fixture = std::thread::spawn(move || -> std::io::Result<()> {
            use std::io::{BufRead, BufReader, Read, Write};
            for reply in ["from-cli", "from-desktop"] {
                let (mut stream, _) = server.accept()?;
                let mut reader = BufReader::new(&stream);
                let mut len = 0;
                for line in reader.by_ref().lines() {
                    let line = line?;
                    if line.is_empty() {
                        break;
                    }
                    if let Some(n) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        len = n.trim().parse().unwrap_or_default();
                    }
                }
                let mut request = vec![0; len];
                reader.read_exact(&mut request)?;
                if reply == "from-desktop" {
                    assert!(String::from_utf8_lossy(&request).contains("from-cli"));
                }
                let chunk = serde_json::json!({"choices":[{"index":0,"delta":{"content":reply},"finish_reason":"stop"}]});
                let body = format!("data: {chunk}\n\ndata: [DONE]\n\n");
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )?;
            }
            Ok(())
        });
        let project = tempfile::tempdir()?;
        let home = tempfile::tempdir()?;
        let root = project.path();
        let config = home.path().join(".config/agentor");
        let home = Some(home.path());
        std::fs::create_dir_all(&config)?;
        std::fs::write(
            config.join("config.toml"),
            format!(
                "[defaults]\nmodel='fixture/default'\n[providers.fixture]\ntype='openai-compatible'\nbase_url='http://{address}/v1'\ndiscovery=false\napi_key='fixture'\n[providers.fixture.models.default]\nid='local'\n[providers.fixture.models.second]\nid='second'\n[agents.reviewer]\ninstructions='Review changes'\nmodel='fixture/default'"
            ),
        )?;
        let cli = |mode| {
            InteractiveSessions::open_with_delegation(
                BootstrapOptions {
                    directory: root,
                    home,
                    config_path: None,
                    profile: None,
                    policy: agentor_runtime::read_only_policy(),
                },
                SessionServices::default(),
                mode,
                false,
            )
        };
        let elevated = agentor_runtime::PermissionMode::ReadWrite;
        let (original, first_view) = cli(Some(elevated))?;
        first_view
            .session
            .send_message("start".into())?
            .wait()
            .await?;
        drop(first_view);
        let first = original.current().number;
        let initial = original.current().settings.clone();
        drop(original);

        let mut desktop = Project::open(root, home)?;
        assert_eq!(desktop.current.permission_policy()?.mode(), elevated);
        assert_eq!(desktop.current.snapshot().messages.len(), 2);
        desktop
            .current
            .send_message("continue".into())?
            .wait()
            .await?;
        fixture.join().map_err(|_| "local provider failed")??;
        let (tx, _) = mpsc::channel(1);
        assert!(desktop.state.models.iter().any(|m| m == "fixture/default"));
        assert!(
            desktop
                .handle(Action::Model(Some("missing/model".into())), &tx)
                .await
                .is_err()
        );
        assert!(
            desktop
                .handle(Action::Profile(Some("missing".into())), &tx)
                .await
                .is_err()
        );
        assert_eq!(desktop.sessions.current().settings, initial);
        desktop
            .handle(Action::Profile(Some("reviewer".into())), &tx)
            .await?;
        desktop
            .handle(Action::Model(Some("fixture/second".into())), &tx)
            .await?;
        assert_eq!(desktop.sessions.profile(), Some("reviewer"));
        assert_eq!(desktop.sessions.model(), Some("fixture/second"));
        let saved = desktop.sessions.current().settings.clone();
        assert_eq!(desktop.current.snapshot().messages.len(), 4);
        desktop
            .handle(Action::Rename("Источник".into()), &tx)
            .await?;
        desktop
            .handle(Action::Create("Fork".into(), true), &tx)
            .await?;
        let fork = desktop.sessions.current().number;
        assert_ne!(first, fork);
        assert_eq!(desktop.current.permission_policy()?.mode(), elevated);
        desktop
            .handle(Action::Create("New".into(), false), &tx)
            .await?;
        let new = desktop.sessions.current().number;
        assert!(desktop.handle(Action::Delete(new), &tx).await.is_err());
        desktop.handle(Action::Switch(first), &tx).await?;
        assert_eq!(desktop.current.permission_policy()?.mode(), elevated);
        desktop.handle(Action::Delete(new), &tx).await?;
        desktop.handle(Action::Refresh, &tx).await?;
        assert_eq!(desktop.state.entries.len(), 2);
        drop(desktop);
        let (mut restored, view) = cli(None)?;
        assert_eq!(restored.current().title, "Источник");
        assert_eq!(restored.current().settings, saved);
        assert_eq!(
            view.session.snapshot().messages.last(),
            Some(&agentor_protocol::DialogueMessage::Agent(
                "from-desktop".into()
            ))
        );
        assert_eq!(view.session.permission_policy()?.mode(), elevated);
        restored.switch(fork)?;
        drop((restored, view));
        let reopened = Project::open(root, home)?;
        assert_eq!(reopened.sessions.current().title, "Fork");
        Ok(())
    }

    #[test]
    fn preserves_utf8_prompt() {
        let text = String::from("Объясни\nкод");
        assert_eq!(
            command(&SessionPhase::Idle, text.clone()),
            SessionCommand::Send(text)
        );
    }

    #[test]
    fn replies_to_pending_question_instead_of_starting_a_turn() {
        let question = Question {
            id: QuestionId(12),
            text: "Which project?".into(),
            options: vec![],
            multiple: false,
        };
        let phase = SessionPhase::WaitingForAnswer(question);
        assert_eq!(
            command(&phase, "agentor".into()),
            SessionCommand::Answer(AnswerQuestion {
                question_id: QuestionId(12),
                answer: QuestionAnswer::Text("agentor".into()),
            })
        );
    }
}
