//! One worker owns project focus. Turn receipts live independently of that focus.
use agentor_desktop_model::activity::QueueId;
use agentor_protocol::{
    AnswerQuestion, QuestionAnswer, SessionCommand, SessionPhase, SessionSnapshot,
};
use agentor_runtime::{
    BootstrapOptions, SessionHandle,
    application::SessionServices,
    interactive::{InteractiveSessions, LaunchSession},
};
use std::{
    collections::{HashMap, VecDeque},
    env,
    error::Error,
    path::{Path, PathBuf},
};
use tokio::sync::{mpsc, oneshot, watch};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

use crate::contracts::{Attachment, Entry};

pub enum Action {
    Agent(agentor_desktop_model::agents::Event),
    WatchAgent(crate::agent_chat::Key, bool),
    SendAgent(
        crate::agent_chat::Key,
        agentor_protocol::SessionInstanceId,
        String,
    ),
    Answer(agentor_protocol::AnswerQuestion),
    Send(String, Vec<Attachment>),
    Mode(agentor_runtime::PermissionMode),
    Model(Option<String>),
    Profile(Option<String>),
    Stop,
    Queue(crate::conversation::QueueAction),
    Switch(i64),
    Preview(i64),
    Create(String),
    Fork(i64, usize),
    Rename(i64, String),
    Delete(i64),
    Resolve(
        agentor_protocol::PermissionRequestId,
        agentor_protocol::PermissionResponse,
    ),
}

#[derive(Clone, Default)]
pub struct State {
    pub inbox: agentor_desktop_model::notifications::Inbox,
    pub snapshot: Option<SessionSnapshot>,
    pub preview: Option<(i64, Arc<agentor_runtime::interactive::SavedDialoguePage>)>,
    pub agents: agentor_desktop_model::agents::Props,
    pub agent_chats: HashMap<crate::agent_chat::Key, SessionSnapshot>,
    pub activity: agentor_desktop_model::activity::Activity,
    pub live_tools: HashMap<String, [String; 2]>,
    pub context: agentor_desktop_model::context::Props,
    pub goal: Option<agentor_desktop_model::activity::Goal>,
    pub tasks: agentor_desktop_model::tasks::Props,
    pub busy: bool,
    pub error: Option<String>,
    pub notice: Option<String>,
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

pub fn connect(
    directory: PathBuf,
    selection: LaunchSession,
) -> (mpsc::Sender<Action>, watch::Receiver<State>) {
    let (tx, rx) = mpsc::channel(1);
    let (updates, state) = watch::channel(State::default());
    std::thread::spawn(move || {
        let run = || -> Result<()> {
            tokio::runtime::Runtime::new()?.block_on(async {
                let project = Project::launch(&directory, env::home_dir().as_deref(), selection)?;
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
        SessionPhase::AnswerRecorded(_) if text.trim() == "/continue" => SessionCommand::Resume,
        _ => SessionCommand::Send(text),
    }
}

use agentor_desktop_model::activity::{Activity, Cursor, QueuedMessage};
use agentor_protocol::CommandId;
use std::sync::{Arc, Mutex};

enum Notice {
    Progress,
    Finished(i64, CommandId, bool, Option<String>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TurnChoices {
    mode: agentor_runtime::PermissionMode,
    model: String,
    profile: Option<String>,
}

struct FollowUp {
    id: u64,
    request: SessionCommand,
    choices: TurnChoices,
}

impl FollowUp {
    fn message(&self) -> Option<QueuedMessage> {
        let (text, images) = match &self.request {
            SessionCommand::Send(text) => (text, 0),
            SessionCommand::SendImages { text, images } => (text, images.len()),
            _ => return None,
        };
        Some(QueuedMessage {
            id: QueueId::FollowUp(self.id),
            text: text.clone(),
            images,
        })
    }
}

struct Receipt {
    stop: Option<oneshot::Sender<()>>,
    preview: String,
    choices: TurnChoices,
}

struct Project {
    activity: HashMap<i64, Arc<Mutex<Activity>>>,
    sessions: InteractiveSessions,
    media: agentor_runtime::media::MediaStore,
    current: SessionHandle,
    turns: HashMap<i64, HashMap<CommandId, Receipt>>,
    selected: HashMap<i64, TurnChoices>,
    follow_ups: HashMap<i64, VecDeque<FollowUp>>,
    next_follow_up: u64,
    errors: HashMap<i64, String>,
    state: State,
    catalog_stamp: Option<(i64, u64)>,
}

impl Project {
    #[cfg(test)]
    fn open(directory: &Path, home: Option<&Path>) -> Result<Self> {
        Self::launch(directory, home, LaunchSession::Default)
    }

    fn launch(directory: &Path, home: Option<&Path>, selection: LaunchSession) -> Result<Self> {
        let (policy, _) =
            agentor_runtime::application::interactive_policy(directory, home, false, None, false)?;
        let (sessions, view) = InteractiveSessions::launch(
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
            selection,
        )?;
        let mut project = Self {
            sessions,
            media: agentor_runtime::media::MediaStore::new(view.workspace.root()),
            current: view.session,
            activity: HashMap::new(),
            turns: HashMap::new(),
            selected: HashMap::new(),
            follow_ups: HashMap::new(),
            next_follow_up: 0,
            errors: HashMap::new(),
            state: State::default(),
            catalog_stamp: None,
        };
        project.refresh()?;
        Ok(project)
    }

    fn selected_choices(&self) -> Result<TurnChoices> {
        if let Some(choices) = self.selected.get(&self.sessions.current().number) {
            return Ok(choices.clone());
        }
        Ok(TurnChoices {
            mode: self.sessions.mode(),
            model: self.sessions.model().ok_or("No selected model")?.to_owned(),
            profile: self.sessions.profile().map(str::to_owned),
        })
    }

    fn refresh(&mut self) -> Result<()> {
        // Load once per session, including switches and forks. Live callbacks
        // append to the same log; never replay on top of a running command.
        if let std::collections::hash_map::Entry::Vacant(slot) =
            self.activity.entry(self.sessions.current().number)
        {
            let transcript = self.current.restored_transcript_with_tools()?;
            // The live snapshot already holds the dialogue; only seed its tool overlay.
            let log =
                Activity::from_restored(transcript.entries().filter_map(|entry| match entry {
                    agentor_runtime::RestoredEntry::Tool(tool) => {
                        let detail = tool.details.as_ref().map(|detail| {
                            agentor_desktop_model::activity::ToolDetail {
                                key: 0,
                                id: detail.id.clone(),
                                name: tool
                                    .label
                                    .split_whitespace()
                                    .next()
                                    .unwrap_or_default()
                                    .to_owned(),
                                arguments: detail.arguments.clone(),
                                result: detail.result.clone(),
                                diff: None,
                            }
                        });
                        Some((tool.after, tool.label.clone(), tool.outcome, detail))
                    }
                    agentor_runtime::RestoredEntry::Message(_) => None,
                }));
            slot.insert(Arc::new(Mutex::new(log)));
        }
        self.sessions.update_models(false);
        self.state.models = self.sessions.models().map(str::to_owned).collect();
        self.state.profiles = self.sessions.profiles().map(str::to_owned).collect();
        self.refresh_catalog()?;
        Ok(())
    }

    fn refresh_catalog(&mut self) -> Result<bool> {
        let stamp = self.sessions.catalog_stamp()?;
        if self.catalog_stamp == Some(stamp) {
            return Ok(false);
        }
        let entries = self.sessions.list()?;
        // Keep the stamp sampled before the read: an external commit racing
        // the SELECT must remain visible to the next poll. Never cache errors.
        self.catalog_stamp = Some(stamp);
        if entries.iter().map(|e| (e.number, &e.title)).eq(self
            .state
            .entries
            .iter()
            .map(|e| (e.number, &e.title)))
        {
            return Ok(false);
        }
        self.state.entries = entries
            .into_iter()
            .map(|entry| Entry {
                number: entry.number,
                title: entry.title,
                busy: false,
                waiting: false,
            })
            .collect();
        Ok(true)
    }

    fn publish(&mut self, updates: &watch::Sender<State>) {
        let current = self.sessions.current().number;
        if self.state.current != Some(current) {
            self.state.agents = Default::default();
            self.state.live_tools = self.current.live_tool_output().into_iter().collect();
        }
        self.state.current = Some(current);
        crate::team_bridge::refresh(&self.current, &mut self.state.agents);
        if let Ok(choices) = self.selected_choices() {
            self.state.mode = format!("{:?}", choices.mode);
            self.state.model = Some(choices.model);
            self.state.profile = choices.profile;
        }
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
        self.state.inbox.sync(current, &self.state.entries);
        let mut state = self.state.clone();
        if let Some(log) = self.activity.get(&current) {
            state.activity = log
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
        }
        state.activity.working = state.busy;
        state.activity.waiting_permission = !state.requests.is_empty();
        state.activity.queued.clear();
        for input in self.current.pending_input().snapshot().1 {
            state
                .activity
                .queued
                .push(agentor_desktop_model::activity::QueuedMessage {
                    id: QueueId::Input(input.id),
                    text: input.text,
                    images: 0,
                });
        }
        if let Some(follow_ups) = self.follow_ups.get(&current) {
            state
                .activity
                .queued
                .extend(follow_ups.iter().filter_map(FollowUp::message));
        }
        // GoalChanged also wakes the focused session's event subscription.
        state.goal = self
            .current
            .subscribe_goal()
            .borrow()
            .as_ref()
            .map(crate::activity::goal);
        state.tasks = agentor_desktop_model::tasks::Props::from_snapshot(&snapshot, |id| {
            self.current.process_label(id)
        });
        state.snapshot = Some(snapshot);
        updates.send_replace(state);
    }

    fn agent_owner(&self, owner: i64) -> Result<SessionHandle> {
        if self.sessions.current().number == owner {
            return Ok(self.current.clone());
        }
        self.sessions
            .background_sessions()
            .into_iter()
            .find_map(|(n, session)| (owner == n).then_some(session))
            .ok_or_else(|| "Agent owner is no longer open".into())
    }

    fn refresh_agent_chats(&mut self) -> bool {
        let mut changed = false;
        for key in self.state.agent_chats.keys().cloned().collect::<Vec<_>>() {
            let snapshot = self.agent_owner(key.owner).ok().and_then(|owner| {
                owner
                    .coordination()
                    .agent_snapshot(&agentor_runtime::team::AgentInstanceId(key.id.clone()))
                    .ok()
            });
            let previous = &self.state.agent_chats[&key];
            match snapshot {
                Some(snapshot) if snapshot.instance_id == previous.instance_id => {
                    if snapshot.revision != previous.revision {
                        self.state.agent_chats.insert(key, snapshot);
                        changed = true;
                    }
                }
                _ => {
                    self.state.agent_chats.remove(&key);
                    changed = true;
                }
            }
        }
        changed
    }

    async fn handle(&mut self, action: Action, notices: &mpsc::Sender<Notice>) -> Result<()> {
        let number = self.sessions.current().number;
        match action {
            Action::Mode(mode) => {
                let mut choices = self.selected_choices()?;
                choices.mode = mode;
                self.selected.insert(number, choices);
                Ok(())
            }
            Action::Model(model) => {
                let mut choices = self.selected_choices()?;
                choices.model = self.sessions.resolve_turn_model(
                    model.as_deref(),
                    choices.profile.as_deref(),
                    Some(&choices.model),
                )?;
                self.selected.insert(number, choices);
                Ok(())
            }
            Action::Profile(profile) => {
                let mut choices = self.selected_choices()?;
                choices.model = self.sessions.resolve_turn_model(
                    None,
                    profile.as_deref(),
                    Some(&choices.model),
                )?;
                choices.profile = profile;
                self.selected.insert(number, choices);
                Ok(())
            }
            Action::Agent(event) => {
                crate::team_bridge::handle(&self.current, &mut self.state.agents, event).await
            }
            Action::WatchAgent(key, watch) => {
                if watch {
                    let snapshot = self
                        .agent_owner(key.owner)?
                        .coordination()
                        .agent_snapshot(&agentor_runtime::team::AgentInstanceId(key.id.clone()))?;
                    self.state.agent_chats.insert(key, snapshot);
                } else {
                    self.state.agent_chats.remove(&key);
                }
                Ok(())
            }
            Action::SendAgent(key, instance, text) => {
                let coordination = self.agent_owner(key.owner)?.coordination();
                let id = agentor_runtime::team::AgentInstanceId(key.id);
                let snapshot = coordination.agent_snapshot(&id)?;
                if snapshot.instance_id != instance {
                    return Err("Agent changed".into());
                }
                match snapshot.phase {
                    SessionPhase::WaitingForAnswer(question) => {
                        coordination.answer(&id, question.id, &text)?
                    }
                    phase => coordination.start(&id, command(&phase, text))?,
                }
                Ok(())
            }
            Action::Queue(change) => {
                use crate::conversation::QueueAction::*;
                let (session, id, text) = match change {
                    Edit(s, id, text) => (s, id, Some(text)),
                    Remove(s, id) => (s, id, None),
                };
                if session != number {
                    return Err("Session changed".into());
                }
                match id {
                    QueueId::Input(input) => {
                        let pending = self.current.pending_input();
                        let changed = match text {
                            Some(text) => pending.edit(input, text)?,
                            None => pending.remove(input)?.is_some(),
                        };
                        if !changed {
                            return Err("Message is no longer queued".into());
                        }
                    }
                    QueueId::FollowUp(id) => {
                        let queue = self
                            .follow_ups
                            .get_mut(&session)
                            .ok_or("Message is no longer queued")?;
                        let index = queue
                            .iter()
                            .position(|item| item.id == id)
                            .ok_or("Message is no longer queued")?;
                        if let Some(text) = text {
                            match &mut queue[index].request {
                                SessionCommand::Send(body)
                                | SessionCommand::SendImages { text: body, .. } => *body = text,
                                _ => return Err("This command cannot be edited".into()),
                            }
                        } else {
                            queue.remove(index);
                            if queue.is_empty() {
                                self.follow_ups.remove(&session);
                            }
                        }
                    }
                }
                Ok(())
            }
            Action::Send(..) | Action::Answer(_) => {
                let phase = self.current.phase();
                let request = match action {
                    Action::Answer(answer) => SessionCommand::Answer(answer),
                    Action::Send(text, attachments) => {
                        if attachments.is_empty()
                            && !matches!(phase, SessionPhase::WaitingForAnswer(_))
                            && text.trim() == "/skills"
                        {
                            self.state.notice =
                                Some(agentor_runtime::format_skill_list(&self.current.skills()?));
                            return Ok(());
                        }
                        if attachments.is_empty()
                            && !matches!(phase, SessionPhase::WaitingForAnswer(_))
                            && let Some(request) = agentor_runtime::parse_skill_command(&text)
                        {
                            request?
                        } else if attachments.is_empty() {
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
                let choices = self.selected_choices()?;
                if matches!(request, SessionCommand::Answer(_) | SessionCommand::Resume) {
                    let owner = self.current.clone();
                    let applied = TurnChoices {
                        mode: self.sessions.mode(),
                        model: self.sessions.model().ok_or("No selected model")?.to_owned(),
                        profile: self.sessions.profile().map(str::to_owned),
                    };
                    let progress = self.progress(number, owner.clone(), notices.clone());
                    let turn = self.sessions.submit_with_mode(request, None, progress)?;
                    self.track(number, turn, "Answer".into(), applied, notices);
                    return Ok(());
                }
                if let Some(turns) = self.turns.get(&number) {
                    let pending = self.current.pending_input();
                    let snapshot = self.current.snapshot();
                    if !self.follow_ups.contains_key(&number)
                        && !pending.is_paused()
                        && snapshot.queued_commands.is_empty()
                        && snapshot
                            .active_command
                            .and_then(|id| turns.get(&id))
                            .is_some_and(|turn| turn.stop.is_some() && turn.choices == choices)
                        && let SessionCommand::Send(text) = &request
                    {
                        pending.push(agentor_runtime::InputKind::Steer, text.clone())?;
                    } else {
                        self.next_follow_up += 1;
                        self.follow_ups
                            .entry(number)
                            .or_default()
                            .push_back(FollowUp {
                                id: self.next_follow_up,
                                request,
                                choices,
                            });
                    }
                    return Ok(());
                }
                self.start_message(number, request, choices, notices).await
            }
            other => self.handle_control(number, other).await,
        }
    }

    async fn start_message(
        &mut self,
        number: i64,
        request: SessionCommand,
        choices: TurnChoices,
        notices: &mpsc::Sender<Notice>,
    ) -> Result<()> {
        let owner = self
            .sessions
            .change_turn_configuration(number, &choices.model, choices.profile.as_deref())
            .await?;
        if number == self.sessions.current().number {
            self.current = owner.clone();
        }
        let preview = match &request {
            SessionCommand::Send(text) | SessionCommand::SendImages { text, .. } => text.clone(),
            _ => "Skill".into(),
        };
        let progress = self.progress(number, owner.clone(), notices.clone());
        let turn =
            self.sessions
                .submit_for_session(number, request, Some(choices.mode), progress)?;
        self.track(number, turn, preview, choices, notices);
        Ok(())
    }

    fn track(
        &mut self,
        number: i64,
        mut turn: agentor_runtime::RunningTurn,
        preview: String,
        choices: TurnChoices,
        notices: &mpsc::Sender<Notice>,
    ) {
        let id = turn.id();
        let (stop, mut cancelled) = oneshot::channel();
        self.turns.entry(number).or_default().insert(
            id,
            Receipt {
                stop: Some(stop),
                preview,
                choices,
            },
        );
        let notices = notices.clone();
        tokio::spawn(async move {
            let result = tokio::select! {
                result = turn.wait_mut() => result,
                _ = &mut cancelled => { turn.cancel(); turn.wait().await }
            };
            let _ = notices
                .send(Notice::Finished(
                    number,
                    id,
                    matches!(
                        &result,
                        Ok(agentor_protocol::CommandResult::Completed {
                            finish_reason: agentor_protocol::FinishReason::Stop,
                            ..
                        })
                    ),
                    result.err().map(|e| e.to_string()),
                ))
                .await;
        });
    }

    async fn handle_control(&mut self, number: i64, action: Action) -> Result<()> {
        match action {
            Action::Stop => {
                let snapshot = self.current.snapshot();
                if let Some(id) = snapshot
                    .active_command
                    .or_else(|| snapshot.queued_commands.first().copied())
                    && let Some(receipt) = self
                        .turns
                        .get_mut(&number)
                        .and_then(|turns| turns.get_mut(&id))
                    && let Some(stop) = receipt.stop.take()
                {
                    let pending = self.current.pending_input();
                    if !pending.snapshot().1.is_empty() {
                        pending.pause(true);
                    }
                    let _ = stop.send(());
                }
                return Ok(());
            }
            Action::Switch(target) => self.current = self.sessions.switch(target)?.session,
            Action::Fork(source, index) => {
                self.current = self.sessions.fork_at(source, index)?.session
            }
            Action::Create(title) => self.current = self.sessions.create(&title, false)?.session,
            Action::Rename(target, title) => self.sessions.rename_number(target, &title)?,
            Action::Delete(target) => {
                if let Some(next) = self.sessions.delete_confirmed(target).await? {
                    self.current = next;
                }
                self.turns.remove(&target);
                self.selected.remove(&target);
                self.follow_ups.remove(&target);
                self.activity.remove(&target);
                self.errors.remove(&target);
            }
            Action::Resolve(id, response) => {
                self.current.permissions().resolve(id, response)?;
                return Ok(());
            }
            _ => unreachable!(),
        }
        self.refresh()
    }

    fn take_receipt(&mut self, number: i64, id: CommandId) -> Option<Receipt> {
        let turns = self.turns.get_mut(&number)?;
        let receipt = turns.remove(&id)?;
        if turns.is_empty() {
            self.turns.remove(&number);
            if let Some(log) = self.activity.get(&number) {
                log.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .end_turn();
            }
        }
        Some(receipt)
    }

    fn progress(
        &mut self,
        number: i64,
        session: agentor_runtime::SessionHandle,
        wake: mpsc::Sender<Notice>,
    ) -> impl for<'a> FnMut(agentor_protocol::Progress<'a>) -> std::io::Result<()> + Send + 'static + use<>
    {
        let log = self.activity.entry(number).or_default().clone();
        let mut cursor = Cursor::default();
        move |event| {
            cursor.record(
                &mut log
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
                event,
                || session.snapshot().messages.len(),
                crate::activity::label,
            );
            let _ = wake.try_send(Notice::Progress);
            Ok(())
        }
    }

    // A final response has no further model step at which to consume steering.
    async fn continue_pending(
        &mut self,
        number: i64,
        owner: SessionHandle,
        choices: TurnChoices,
        drain_steering: bool,
        notices: &mpsc::Sender<Notice>,
    ) -> Result<()> {
        if matches!(
            owner.phase(),
            SessionPhase::WaitingForAnswer(_) | SessionPhase::Failed
        ) {
            return Ok(());
        }
        if drain_steering && let Some(input) = owner.pending_input().take_next()? {
            let turn = owner.try_submit_pending_with_progress(
                input.id,
                self.progress(number, owner.clone(), notices.clone()),
            )?;
            self.track(number, turn, input.text, choices, notices);
            return Ok(());
        }
        while let Some(queue) = self.follow_ups.get_mut(&number) {
            let next = queue.pop_front();
            if queue.is_empty() {
                self.follow_ups.remove(&number);
            }
            if let Some(next) = next {
                let preview = next.message().map_or_else(|| "Skill".into(), |m| m.text);
                match self
                    .start_message(number, next.request, next.choices, notices)
                    .await
                {
                    Ok(()) => break,
                    Err(error) => {
                        self.errors.insert(
                            number,
                            format!("{}: {error}", preview.chars().take(100).collect::<String>()),
                        );
                    }
                }
            }
        }
        Ok(())
    }

    async fn serve(
        mut self,
        mut actions: mpsc::Receiver<Action>,
        updates: &watch::Sender<State>,
    ) -> Result<()> {
        // Only wake-ups are coalesced. One session subscription tracks the focused
        // snapshot (including task updates after the last foreground turn).
        let (tx, mut rx) = mpsc::channel(1);
        let mut permissions = self.current.permissions().subscribe();
        self.state.requests = permissions.snapshot();
        let mut context = crate::context_bridge::subscribe(&self.current, &mut self.state.context);
        let mut events = self.current.updates();
        // Workers can finish after the parent stops publishing events.
        let mut team_tick = tokio::time::interval(std::time::Duration::from_millis(500));
        team_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        self.publish(updates);
        loop {
            let instance = self.current.snapshot().instance_id;
            tokio::select! {
                Some(_) = events.recv() => {}
                Ok(()) = context.changed() => {
                    let Some(report) = *context.borrow_and_update() else { continue };
                    let next = crate::context_bridge::report(report);
                    if next == self.state.context { continue; }
                    self.state.context = next;
                }
                _ = team_tick.tick() => {
                    let mut next = self.state.agents.clone();
                    crate::team_bridge::refresh(&self.current, &mut next);
                    // Other clients can change the catalog while this folder is idle.
                    let changed = self.refresh_catalog().unwrap_or(false) | self.refresh_agent_chats();
                    let live_tools = self.current.live_tool_output().into_iter().collect();
                    if !changed && next == self.state.agents && live_tools == self.state.live_tools { continue; }
                    self.state.live_tools = live_tools;
                    self.state.agents = next;
                }
                Some(requests) = permissions.changed()=> self.state.requests=requests,
                action = actions.recv() => {
                    let Some(action) = action else { break };
                    let action = match action {
                        Action::Preview(number) => {
                            if let Ok(Some(page)) = self.sessions.preview_saved_dialogue(number, crate::saved_history::PAGE) {
                                self.errors.remove(&self.sessions.current().number);
                                self.state.preview = Some((number, Arc::new(page)));
                                self.state.ack += 1;
                                self.publish(updates);
                                continue;
                            }
                            Action::Switch(number)
                        }
                        action => action,
                    };
                    self.errors.remove(&self.sessions.current().number);
                    let reconnect = matches!(action,Action::Switch(_) | Action::Create(..) | Action::Fork(..) | Action::Delete(_));
                    let leaves_preview = match &action {
                        Action::Delete(number) => self.state.preview.as_ref().is_some_and(|(target, _)| target == number),
                        _ => reconnect,
                    };
                    if let Err(error) = self.handle(action, &tx).await {
                        self.errors.insert(self.sessions.current().number, error.to_string());
                    } else if leaves_preview {
                        self.state.preview = None;
                    }
                    self.state.ack += 1;
                }
                Some(notice) = rx.recv() => {
                    if let Notice::Finished(number, id, completed, mut error) = notice {
                        let Some(receipt) = self.take_receipt(number, id) else { continue };
                        if !self.turns.contains_key(&number) {
                            let drain_steering = completed && receipt.stop.is_some();
                            if let Ok(owner) = self.agent_owner(number)
                                && let Err(err) = self.continue_pending(number, owner, receipt.choices, drain_steering, &tx).await {
                                error = Some(err.to_string());
                            }
                        }
                        if !self.turns.contains_key(&number) && receipt.stop.is_some() {
                            self.state.inbox.finished(number, error.is_some());
                        }
                        // The model may have renamed a foreground or background session.
                        if let Err(error) = self.refresh() {
                            self.errors.insert(number, error.to_string());
                        }
                        if let Some(error) = error {
                            self.errors.insert(number, format!("{}: {error}", receipt.preview.chars().take(100).collect::<String>()));
                        }
                    }
                }
            }
            if self.current.snapshot().instance_id != instance {
                permissions = self.current.permissions().subscribe();
                self.state.requests = permissions.snapshot();
                self.state.live_tools = self.current.live_tool_output().into_iter().collect();
                events = self.current.updates();
                context = crate::context_bridge::subscribe(&self.current, &mut self.state.context);
            }
            self.publish(updates);
        }
        for stop in self
            .turns
            .values_mut()
            .flat_map(|turns| turns.values_mut())
            .filter_map(|receipt| receipt.stop.take())
        {
            let _ = stop.send(());
        }
        while !self.turns.is_empty() {
            if let Some(Notice::Finished(number, id, _, _)) = rx.recv().await {
                self.take_receipt(number, id);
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
    async fn opening_a_folder_starts_one_untitled_session() -> Result<()> {
        let project = tempfile::tempdir()?;
        let home = tempfile::tempdir()?;
        let config = home.path().join(".config/agentor");
        std::fs::create_dir_all(&config)?;
        std::fs::write(
            config.join("config.toml"),
            "[defaults]\nmodel='fixture/default'\n[providers.fixture]\ntype='openai-compatible'\nbase_url='http://127.0.0.1:1/v1'\ndiscovery=false\napi_key='fixture'\n[providers.fixture.models.default]\nid='local'",
        )?;
        let mut desktop = Project::launch(
            project.path(),
            Some(home.path()),
            LaunchSession::New(String::new()),
        )?;
        let first = desktop.sessions.current().number;
        let (updates, state) = watch::channel(State::default());
        desktop.publish(&updates);
        assert_eq!(state.borrow().current, Some(first));
        assert_eq!(desktop.state.entries.len(), 1);
        assert_eq!(desktop.state.entries[0].title, "Untitled");
        assert!(desktop.current.snapshot().messages.is_empty());
        let (tx, _rx) = mpsc::channel(1);
        desktop.handle(Action::Create(String::new()), &tx).await?;
        desktop.publish(&updates);
        let next = desktop.sessions.current().number;
        assert_ne!(next, first);
        assert_eq!(state.borrow().current, Some(next));
        assert_eq!(desktop.state.entries.len(), 2);
        assert!(
            desktop
                .state
                .entries
                .iter()
                .all(|entry| entry.title == "Untitled")
        );
        assert!(desktop.current.snapshot().messages.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn shared_catalog_keeps_cli_mode_and_restores_focus() -> Result<()> {
        let server = std::net::TcpListener::bind("127.0.0.1:0")?;
        let address = server.local_addr()?;
        let (release, gate) = std::sync::mpsc::channel();
        let fixture = std::thread::spawn(move || -> std::io::Result<()> {
            use std::io::{BufRead, BufReader, Read, Write};
            for reply in [
                "tools",
                "from-cli",
                "desktop-tools",
                "first-desktop-reply",
                "second-desktop-reply",
                "from-desktop",
            ] {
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
                if reply == "desktop-tools" {
                    gate.recv_timeout(std::time::Duration::from_secs(10))
                        .unwrap();
                }
                let body = String::from_utf8_lossy(&request);
                if matches!(
                    reply,
                    "first-desktop-reply" | "second-desktop-reply" | "from-desktop"
                ) {
                    let json: serde_json::Value = serde_json::from_slice(&request)?;
                    assert!(body.contains("from-cli") && body.contains("edited follow-up"));
                    assert!(!body.contains("discard me"));
                    match reply {
                        "first-desktop-reply" => {
                            assert_eq!(json["model"], "local");
                            assert!(!body.contains("with reviewer"));
                        }
                        "second-desktop-reply" => {
                            assert_eq!(json["model"], "second");
                            assert!(
                                body.contains("Review changes") && body.contains("with reviewer")
                            );
                            assert!(!body.contains("without reviewer"));
                        }
                        _ => {
                            assert_eq!(json["model"], "local");
                            assert!(!body.contains("Review changes"));
                            assert!(
                                body.contains("with reviewer") && body.contains("without reviewer")
                            );
                        }
                    }
                }
                let chunk = if matches!(reply, "tools" | "desktop-tools") {
                    serde_json::json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"tool-1","type":"function","function":{"name":"glob","arguments":r#"{"pattern":"*.rs"}"#}}]},"finish_reason":"tool_calls"}]})
                } else {
                    serde_json::json!({"choices":[{"index":0,"delta":{"content":reply},"finish_reason":"stop"}]})
                };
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

        let dir = crate::projects::canonical_project(root)?;
        let registry = crate::projects::Registry::open(&config).map_err(|e| e.to_string())?;
        registry.register(&dir).map_err(|e| e.to_string())?;
        drop(registry);
        let paths = crate::projects::Registry::open(&config)
            .and_then(|mut db| db.restore(&config))
            .map_err(|e| e.to_string())?;
        assert_eq!(paths, [dir]);
        let group = crate::projects::group(paths.into_iter().next().unwrap());
        assert_eq!(group.entries.len(), 1);
        assert_eq!(group.entries[0].number, first);

        let mut desktop = Project::open(root, home)?;
        assert_eq!(desktop.current.permission_policy()?.mode(), elevated);
        assert_eq!(desktop.current.snapshot().messages.len(), 2);
        // A full read would replace the deliberately different cached title.
        let original = std::mem::replace(&mut desktop.state.entries[0].title, "cached only".into());
        assert!(!desktop.refresh_catalog()?);
        assert_eq!(desktop.state.entries[0].title, "cached only");
        desktop.state.entries[0].title = original;
        let (actions, rx) = mpsc::channel(2);
        let (updates, mut state) = watch::channel(State::default());
        let owner = desktop.current.clone();
        let (mut external, external_view) = cli(None)?;
        let client = async move {
            use agentor_runtime::team::AgentInstanceId;
            use std::time::Duration;
            let limit = Duration::from_secs(5);
            external.rename("External title").unwrap();
            tokio::time::timeout(
                limit,
                state.wait_for(|s| {
                    s.entries
                        .iter()
                        .any(|e| e.number == first && e.title == "External title")
                }),
            )
            .await
            .unwrap()
            .unwrap();
            drop((external, external_view));
            let initial = tokio::time::timeout(limit, state.wait_for(|s| s.current.is_some()))
                .await
                .unwrap()
                .unwrap()
                .context
                .clone();
            owner.create_team("Review", None, None, None).unwrap();
            let id = AgentInstanceId("test-worker".into());
            owner
                .coordination()
                .open(
                    id.clone(),
                    BootstrapOptions {
                        directory: root,
                        home,
                        config_path: None,
                        profile: None,
                        policy: agentor_runtime::read_only_policy(),
                    },
                    Some("reviewer"),
                )
                .unwrap();
            tokio::time::timeout(limit, state.wait_for(|s| s.agents.agents.len() == 1))
                .await
                .unwrap()
                .unwrap();
            owner.coordination().close(&id).unwrap();
            tokio::time::timeout(
                limit,
                state.wait_for(|s| s.agents.agents.is_empty() && s.agents.error.is_none()),
            )
            .await
            .unwrap()
            .unwrap();
            for text in ["continue", "follow-up"] {
                if text == "follow-up" {
                    tokio::time::timeout(
                        limit,
                        state.wait_for(|s| {
                            s.ack == 1
                                && matches!(
                                    s.context,
                                    agentor_desktop_model::context::Props::Ready(_)
                                )
                        }),
                    )
                    .await
                    .unwrap()
                    .unwrap();
                }
                actions
                    .send(Action::Send(text.into(), vec![]))
                    .await
                    .unwrap();
            }
            // No response can finish until the in-flight context is visible.
            tokio::time::timeout(
                limit,
                state.wait_for(|s| {
                    s.busy
                        && s.context != initial
                        && matches!(s.context, agentor_desktop_model::context::Props::Ready(_))
                }),
            )
            .await
            .unwrap()
            .unwrap();
            use crate::conversation::QueueAction;
            let id = tokio::time::timeout(
                limit,
                state.wait_for(|s| !s.activity.queued.is_empty() || s.error.is_some()),
            )
            .await
            .unwrap()
            .unwrap();
            assert!(id.error.is_none(), "{:?}", id.error);
            let first_id = id.activity.queued[0].id;
            drop(id);
            let id = first_id;
            actions
                .send(Action::Queue(QueueAction::Edit(
                    first,
                    id,
                    "edited follow-up".into(),
                )))
                .await
                .unwrap();
            actions
                .send(Action::Send("discard me".into(), vec![]))
                .await
                .unwrap();
            let remove = {
                let s = state.wait_for(|s| s.ack == 4).await.unwrap();
                assert_eq!(s.activity.queued[0].text, "edited follow-up");
                assert_eq!(s.activity.queued[0].id, id);
                s.activity.queued[1].id
            };
            actions
                .send(Action::Queue(QueueAction::Remove(first, remove)))
                .await
                .unwrap();
            assert_eq!(
                state
                    .wait_for(|s| s.ack == 5)
                    .await
                    .unwrap()
                    .activity
                    .queued
                    .len(),
                1
            );
            assert!(matches!(id, QueueId::Input(_)));
            for action in [
                Action::Profile(Some("reviewer".into())),
                Action::Model(Some("fixture/second".into())),
                Action::Send("with reviewer".into(), vec![]),
                Action::Profile(None),
                Action::Send("without reviewer".into(), vec![]),
            ] {
                actions.send(action).await.unwrap();
            }
            {
                let s = tokio::time::timeout(limit, state.wait_for(|s| s.ack == 10))
                    .await
                    .unwrap()
                    .unwrap();
                assert!(s.error.is_none(), "{:?}", s.error);
                assert_eq!(s.activity.queued.len(), 3);
                assert!(matches!(s.activity.queued[1].id, QueueId::FollowUp(_)));
                assert_eq!(s.model.as_deref(), Some("fixture/default"));
                assert_eq!(s.profile, None);
            }
            release.send(()).unwrap();
            tokio::time::timeout(limit, state.wait_for(|s| s.ack == 10 && !s.busy))
                .await
                .unwrap()
                .unwrap()
                .clone()
        };
        let (served, final_state) = tokio::join!(desktop.serve(rx, &updates), client);
        served?;
        assert!(final_state.error.is_none(), "{:?}", final_state.error);
        assert!(final_state.activity.queued.is_empty());
        let messages = final_state.snapshot.unwrap().messages;
        assert_eq!(messages.len(), 9);
        assert_eq!(
            messages[3],
            agentor_protocol::DialogueMessage::User("edited follow-up".into())
        );
        let mut desktop = Project::open(root, home)?;
        assert_eq!(
            final_state
                .activity
                .steps
                .iter()
                .map(|step| step.after)
                .collect::<Vec<_>>(),
            [1, 3]
        );
        let (published, restored) = watch::channel(State::default());
        desktop.publish(&published);
        assert_eq!(restored.borrow().activity.steps, final_state.activity.steps);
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
        let selected = desktop.selected_choices()?;
        assert_eq!(selected.profile.as_deref(), Some("reviewer"));
        assert_eq!(selected.model, "fixture/second");
        let saved = desktop.sessions.current().settings.clone();
        assert_eq!(desktop.current.snapshot().messages.len(), 9);
        desktop
            .handle(Action::Rename(first, "Источник".into()), &tx)
            .await?;
        let original_messages = desktop.current.snapshot().messages;
        assert!(original_messages.len() > 2);
        assert!(
            desktop
                .handle(Action::Fork(first, original_messages.len()), &tx)
                .await
                .is_err()
        );
        desktop.handle(Action::Fork(first, 1), &tx).await?;
        let fork = desktop.sessions.current().number;
        assert_eq!(
            desktop.current.snapshot().messages.as_slice(),
            &original_messages[..2]
        );
        assert_ne!(first, fork);
        assert_eq!(desktop.current.permission_policy()?.mode(), elevated);
        desktop.handle(Action::Create("New".into()), &tx).await?;
        let new = desktop.sessions.current().number;
        desktop.handle(Action::Delete(new), &tx).await?;
        assert_ne!(desktop.sessions.current().number, new);
        assert!(!desktop.activity.contains_key(&new));
        desktop.handle(Action::Switch(first), &tx).await?;
        assert_eq!(desktop.current.permission_policy()?.mode(), elevated);
        desktop
            .handle(Action::Mode(agentor_runtime::PermissionMode::ReadOnly), &tx)
            .await?;
        assert_eq!(
            desktop.selected_choices()?.mode,
            agentor_runtime::PermissionMode::ReadOnly
        );
        desktop.handle(Action::Mode(elevated), &tx).await?;
        assert!(!desktop.refresh_catalog()?);
        assert_eq!(desktop.state.entries.len(), 2);
        drop(desktop);
        // The history browser reads the same saved dialogue without a SessionHandle.
        let mut page = agentor_runtime::project_data::saved_dialogue_page(root, first, None, 2)?;
        assert_eq!(page.total, original_messages.len());
        let mut pages = vec![page.messages];
        while let Some(cursor) = page.older {
            page =
                agentor_runtime::project_data::saved_dialogue_page(root, first, Some(&cursor), 2)?;
            pages.push(page.messages);
        }
        assert!(
            pages
                .into_iter()
                .rev()
                .flatten()
                .eq(original_messages.iter().cloned())
        );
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
        assert_eq!(
            reopened.sessions.current().title,
            format!("Fork #{first} · 2")
        );
        // A cold selection returns a bounded page without changing runtime focus.
        let (requests, rx) = mpsc::channel(2);
        let (updates, mut state) = watch::channel(State::default());
        let expected = original_messages.last().cloned();
        let browse = async move {
            requests.send(Action::Preview(first)).await.unwrap();
            {
                let view = state.wait_for(|s| s.ack == 1).await.unwrap();
                assert_eq!(view.current, Some(fork));
                let (number, page) = view.preview.as_ref().unwrap();
                assert_eq!(*number, first);
                assert_eq!(page.messages.last().cloned(), expected);
            }
            requests.send(Action::Switch(first)).await.unwrap();
            {
                let view = state.wait_for(|s| s.ack == 2).await.unwrap();
                assert_eq!(view.current, Some(first));
                assert!(view.preview.is_none());
            }
            requests.send(Action::Preview(fork)).await.unwrap();
            let view = state.wait_for(|s| s.ack == 3).await.unwrap();
            assert_eq!(view.current, Some(fork));
            assert!(view.preview.is_none());
        };
        let (served, completed) = tokio::join!(
            reopened.serve(rx, &updates),
            tokio::time::timeout(std::time::Duration::from_secs(5), browse)
        );
        completed?;
        served?;
        let mut reopened = Project::open(root, home)?;
        reopened.handle(Action::Delete(first), &tx).await?;
        assert_eq!(reopened.sessions.current().number, fork);
        reopened.handle(Action::Delete(fork), &tx).await?;
        assert_eq!(reopened.state.entries.len(), 1);
        assert_ne!(reopened.sessions.current().number, fork);
        assert!(reopened.current.snapshot().messages.is_empty());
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
