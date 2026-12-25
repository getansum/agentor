//! One worker owns project focus. Turn receipts live independently of that focus.
use agentor_desktop_model::{
    activity::QueueId,
    composer::{ModelOption, ModelSelection},
    conversation::RecoveryNotice,
};
use agentor_protocol::{
    AnswerQuestion, QuestionAnswer, ReasoningEffort, SessionCommand, SessionPhase, SessionSnapshot,
};
use agentor_runtime::{
    BootstrapOptions, SessionHandle,
    application::SessionServices,
    interactive::{DesktopFollowUp, InteractiveSessions, LaunchSession, TurnChoices},
    saved_sessions::{ExternalActionKind, ExternalActionStatus},
};
use std::{
    collections::{HashMap, HashSet},
    env,
    error::Error,
    path::{Path, PathBuf},
};
use tokio::sync::{mpsc, oneshot, watch};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

use crate::{
    agent_chat::Key,
    contracts::{Attachment, Entry},
};
use agentor_protocol::{PermissionRequestId, PermissionResponse, SessionInstanceId, TaskIdentity};
mod worker;
pub use worker::AgentChatState;

/// Keep file references as paths; agents access their contents through normal tools and permissions.
fn attachment_command(
    media: &agentor_runtime::media::MediaStore,
    mut text: String,
    attachments: &[Attachment],
) -> std::io::Result<SessionCommand> {
    let mut images = Vec::new();
    for attachment in attachments {
        match attachment {
            Attachment::Clipboard(bytes) => images.push(media.store(bytes)?),
            Attachment::File(path) => {
                let path = std::fs::canonicalize(path)?;
                if let Some(image) = media.import_if_image(&path)? {
                    images.push(image);
                } else {
                    let path = path
                        .to_str()
                        .ok_or_else(|| std::io::Error::other("File path is not valid UTF-8"))?;
                    text.push_str("\n\nAttached file (read using available tools): ");
                    text.push_str(&serde_json::to_string(path)?);
                }
            }
        }
    }
    if images.is_empty() {
        Ok(SessionCommand::Send(text))
    } else {
        Ok(SessionCommand::SendImages { text, images })
    }
}

#[cfg(test)]
mod attachment_tests {
    use super::*;

    #[test]
    fn paths_and_images_are_identified_by_content() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        let media = agentor_runtime::media::MediaStore::new(&root);
        let file = dir.path().join("document.png");
        let image = dir.path().join("image.txt");
        let gif = b"GIF89a\x01\x00\x01\x00\x80\x00\x00\x00\x00\x00\xff\xff\xff\x21\xf9\x04\x01\x00\x00\x00\x00\x2c\x00\x00\x00\x00\x01\x00\x01\x00\x00\x02\x02\x44\x01\x00\x3b";
        std::fs::write(&file, b"private contents")?;
        std::fs::write(&image, gif)?;
        let command =
            attachment_command(&media, "hello".into(), &[Attachment::File(file.clone())])?;
        let SessionCommand::Send(text) = command else {
            panic!("expected path")
        };
        assert!(text.contains(&serde_json::to_string(
            file.canonicalize()?.to_str().unwrap()
        )?));
        assert!(!text.contains("private contents"));
        assert!(!dir.path().join(".agentor").exists());
        let command = attachment_command(
            &media,
            "hello".into(),
            &[Attachment::File(file), Attachment::File(image)],
        )?;
        let SessionCommand::SendImages { text, images } = command else {
            panic!("expected image")
        };
        assert!(text.contains("document.png"));
        assert_eq!(media.load(&images[0])?, gif);
        assert!(
            attachment_command(
                &media,
                String::new(),
                &[Attachment::File(dir.path().to_owned())]
            )
            .is_err()
        );
        assert!(
            attachment_command(
                &media,
                String::new(),
                &[Attachment::File(dir.path().join("missing"))]
            )
            .is_err()
        );
        Ok(())
    }
}

pub enum Action {
    Agent(agentor_desktop_model::agents::Event),
    WatchAgent(crate::agent_chat::Key, bool),
    SendAgent(
        crate::agent_chat::Key,
        agentor_protocol::SessionInstanceId,
        String,
    ),
    SendAgentImages(Key, SessionInstanceId, String, Vec<Attachment>),
    AnswerAgent(Key, SessionInstanceId, AnswerQuestion),
    ResumeAgent(Key, SessionInstanceId),
    StopAgent(Key, SessionInstanceId),
    CancelAgentTask(Key, SessionInstanceId, TaskIdentity),
    ChangeAgentQueue(Key, SessionInstanceId, QueueId, Option<String>),
    ResolveAgent(
        Key,
        SessionInstanceId,
        PermissionRequestId,
        PermissionResponse,
    ),
    Answer(agentor_protocol::AnswerQuestion),
    Send(String, Vec<Attachment>),
    Mode(agentor_runtime::PermissionMode),
    Model(ModelSelection),
    Profile(Option<String>),
    Stop,
    CancelTask(TaskIdentity),
    Queue(crate::conversation::QueueAction),
    DismissRecovery(i64),
    Switch(i64),
    DismissNotification(i64),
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
    pub media_root: Option<PathBuf>,
    pub inbox: agentor_desktop_model::notifications::Inbox,
    pub snapshot: Option<SessionSnapshot>,
    pub recovery: RecoveryNotice,
    pub agents: agentor_desktop_model::agents::Props,
    pub agent_chats: HashMap<Key, AgentChatState>,
    pub attention: Vec<agentor_desktop_model::notifications::Attention>,
    pub agent_ack_error: Option<String>,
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
    pub models: Vec<ModelOption>,
    pub profiles: Vec<String>,
    pub effort: Option<ReasoningEffort>,
    pub requests: Vec<agentor_protocol::PermissionRequest>,
}

fn recovery_notice(
    latest_turn_cancelled: bool,
    attempts: impl IntoIterator<Item = (ExternalActionKind, ExternalActionStatus)>,
) -> RecoveryNotice {
    let mut notice = RecoveryNotice {
        interrupted_turns: usize::from(latest_turn_cancelled),
        unknown_actions: 0,
    };
    for (kind, status) in attempts {
        // Unresolved worker questions are NeedsInput, not unknown outcomes.
        if matches!(
            status,
            ExternalActionStatus::OutcomeUnknown | ExternalActionStatus::EffectsUnconfirmed
        ) {
            if matches!(
                kind,
                ExternalActionKind::Turn | ExternalActionKind::ContinueTurn
            ) {
                notice.interrupted_turns += 1;
            } else {
                notice.unknown_actions += 1;
            }
        }
    }
    notice
}

fn cancel_task(session: &SessionHandle, id: TaskIdentity) -> Result<()> {
    let task = session
        .list_tasks()?
        .into_iter()
        .find(|task| task.key.identity() == id)
        .ok_or("Task is no longer available")?;
    if session.cancel_task(task.key)? == agentor_runtime::tasks::CancelOutcome::NotFound {
        return Err("Task is no longer available".into());
    }
    Ok(())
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
    Worker,
    Finished(i64, CommandId, bool, Option<String>),
}

fn queued_message(entry: DesktopFollowUp) -> QueuedMessage {
    let (text, images) = match entry.request {
        SessionCommand::Send(text) => (text, 0),
        SessionCommand::SendImages { text, images } => (text, images.len()),
        SessionCommand::UseSkill { id, .. } => (format!("Skill: {id}"), 0),
        _ => ("Unsupported queued command".into(), 0),
    };
    QueuedMessage {
        id: QueueId::FollowUp(entry.id),
        text,
        images,
    }
}

enum TurnStop {
    Cancel,
    Suspend,
}

struct Receipt {
    stop: Option<oneshot::Sender<TurnStop>>,
    preview: String,
    choices: TurnChoices,
}

struct Project {
    activity: HashMap<i64, Arc<Mutex<Activity>>>,
    sessions: InteractiveSessions,
    media: agentor_runtime::media::MediaStore,
    current: SessionHandle,
    resume_on_start: bool,
    turns: HashMap<i64, HashMap<CommandId, Receipt>>,
    enabled: HashMap<i64, SessionInstanceId>,
    sleeping: HashMap<i64, (SessionHandle, TurnChoices)>,
    selected: HashMap<i64, TurnChoices>,
    // A restored FIFO is visible immediately but not armed for dispatch.
    live_follow_ups: HashSet<i64>,
    // Notices the operator closed; they stay closed until the session is reopened.
    dismissed_recovery: HashSet<i64>,
    errors: HashMap<i64, String>,
    state: State,
    catalog_stamp: Option<(i64, u64)>,
    worker_watches: HashMap<Key, worker::Watch>,
}

impl Project {
    #[cfg(test)]
    fn open(directory: &Path, home: Option<&Path>) -> Result<Self> {
        Self::launch(directory, home, LaunchSession::Default)
    }

    fn launch(directory: &Path, home: Option<&Path>, selection: LaunchSession) -> Result<Self> {
        let resume_on_start = matches!(&selection, LaunchSession::Restore { .. });
        let (policy, _) =
            agentor_runtime::application::interactive_policy(directory, home, false, None, false)?;
        let (sessions, view) = InteractiveSessions::launch(
            BootstrapOptions {
                directory,
                home,
                config_path: None,
                profile: None,
                policy,
                environment: None,
            },
            SessionServices::default(),
            None,
            policy.workspace_trust() != agentor_runtime::WorkspaceTrust::Untrusted,
            selection,
        )?;
        sessions.init_desktop_queue()?;
        let mut project = Self {
            sessions,
            media: agentor_runtime::media::MediaStore::new(view.workspace.root()),
            current: view.session,
            resume_on_start,
            activity: HashMap::new(),
            turns: HashMap::new(),
            enabled: HashMap::new(),
            sleeping: HashMap::new(),
            selected: HashMap::new(),
            live_follow_ups: HashSet::new(),
            dismissed_recovery: HashSet::new(),
            errors: HashMap::new(),
            state: State {
                media_root: Some(view.workspace.root().to_owned()),
                ..State::default()
            },
            catalog_stamp: None,
            worker_watches: HashMap::new(),
        };
        project.refresh()?;
        Ok(project)
    }

    fn selected_choices(&self) -> Result<TurnChoices> {
        if let Some(choices) = self.selected.get(&self.sessions.current().number) {
            return Ok(choices.clone());
        }
        self.applied_choices()
    }

    fn applied_choices(&self) -> Result<TurnChoices> {
        Ok(TurnChoices {
            mode: self.sessions.mode(),
            model: self.sessions.model().ok_or("No selected model")?.to_owned(),
            profile: self.sessions.profile().map(str::to_owned),
            effort: self.sessions.reasoning_effort(),
        })
    }

    fn enable_wakeup(&mut self, number: i64, session: &SessionHandle) -> Result<()> {
        let instance = session.snapshot().instance_id;
        if self.enabled.get(&number) != Some(&instance) && session.phase() == SessionPhase::Idle {
            session.enable_wakeup()?;
            self.enabled.insert(number, instance);
            self.sleeping.remove(&number);
        }
        Ok(())
    }

    fn refresh(&mut self) -> Result<()> {
        self.enable_wakeup(self.sessions.current().number, &self.current.clone())?;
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
                                summary: None,
                                images: detail.images.clone(),
                            }
                        });
                        Some((tool.after, tool.label.clone(), tool.outcome, detail))
                    }
                    agentor_runtime::RestoredEntry::Message(_) => None,
                }));
            slot.insert(Arc::new(Mutex::new(log)));
        }
        self.sessions.update_models(false);
        self.state.models = self
            .sessions
            .models()
            .map(|key| ModelOption {
                key: key.to_owned(),
                configured_effort: self.sessions.configured_reasoning_effort(key),
                efforts: self.sessions.reasoning_efforts(key),
            })
            .collect();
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

    // Observe all live workers, including those without an open chat tab.
    fn refresh_attention(&mut self) -> bool {
        use agentor_desktop_model::notifications::Attention;
        let mut next = vec![];
        for (owner, session) in
            self.sessions
                .background_sessions()
                .into_iter()
                .chain(std::iter::once((
                    self.sessions.current().number,
                    self.current.clone(),
                )))
        {
            let Ok(workers) = session.coordination().worker_phases() else {
                continue;
            };
            for (id, instance, phase) in workers {
                if let SessionPhase::WaitingForAnswer(q) = phase {
                    next.push(Attention {
                        owner,
                        agent: id.0.clone(),
                        instance: instance.0,
                        request: q.id.0,
                        permission: false,
                        text: q.text,
                    });
                }
                for r in session
                    .permissions()
                    .subscribe_for_session(instance)
                    .snapshot()
                {
                    let p = agentor_desktop_model::permissions::prompt(&r.operation);
                    next.push(Attention {
                        owner,
                        agent: id.0.clone(),
                        instance: instance.0,
                        request: r.id.0,
                        permission: true,
                        text: format!("{} · {}", p.title, p.target),
                    });
                }
            }
        }
        next.sort_by_key(|r| (r.owner, r.instance, r.permission, r.request));
        if next == self.state.attention {
            return false;
        }
        self.state.inbox.workers(&next);
        self.state.attention = next;
        true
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
            self.state.effort = choices.effort;
            self.state.mode = format!("{:?}", choices.mode);
            self.state.model = Some(choices.model);
            self.state.profile = choices.profile;
        } else {
            self.state.effort = None;
        }
        self.state.busy = self.turns.contains_key(&current) || self.sleeping.contains_key(&current);
        self.state.error = self.errors.get(&current).cloned();
        let (snapshot, pending, activity) = {
            let log = self.activity.get(&current).map(|log| {
                log.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
            });
            let (snapshot, pending) = self.current.snapshot_with_pending_input();
            (snapshot, pending, log.map(|log| log.clone()))
        };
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
        for r in &self.state.attention {
            waiting.insert(r.owner, true);
        }
        if !self.state.requests.is_empty() {
            waiting.insert(current, true);
        }
        for entry in &mut self.state.entries {
            entry.busy =
                self.turns.contains_key(&entry.number) || self.sleeping.contains_key(&entry.number);
            entry.waiting = waiting.get(&entry.number).copied().unwrap_or(false);
        }
        self.state.inbox.sync(current, &self.state.entries);
        let mut state = self.state.clone();
        if let Some(activity) = activity {
            state.activity = activity;
        }
        state.activity.working = state.busy;
        state.activity.waiting_permission = !state.requests.is_empty();
        state.activity.queued.clear();
        for input in pending {
            state
                .activity
                .queued
                .push(agentor_desktop_model::activity::QueuedMessage {
                    id: QueueId::Input(input.id),
                    text: input.text,
                    images: input.images.len(),
                });
        }
        match self.sessions.desktop_follow_ups(current) {
            Ok(entries) => {
                if !entries.is_empty() && !self.live_follow_ups.contains(&current) {
                    state.notice.get_or_insert_with(|| {
                        "Follow-up queue paused. Send /continue to resume.".into()
                    });
                }
                state
                    .activity
                    .queued
                    .extend(entries.into_iter().map(queued_message));
            }
            Err(error) => {
                state.error.get_or_insert_with(|| error.to_string());
            }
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
        state.recovery = if self.dismissed_recovery.contains(&current) {
            RecoveryNotice::default()
        } else {
            // A command accepted since opening supersedes the cancelled turn that
            // was on record at open. Unknown tool outcomes stay until reviewed.
            let interrupted = !self.current.turn_started_after_open();
            recovery_notice(
                interrupted && self.current.latest_cancelled_turn_at_open(),
                self.current
                    .unresolved_attempts_at_open()
                    .iter()
                    .filter(|attempt| {
                        interrupted
                            || !matches!(
                                attempt.kind,
                                ExternalActionKind::Turn | ExternalActionKind::ContinueTurn
                            )
                    })
                    .map(|attempt| (attempt.kind, attempt.status)),
            )
        };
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

    fn select_model(&mut self, choices: &mut TurnChoices, model: String) {
        if model != choices.model
            && let Some(effort) = choices.effort
            && !self.sessions.reasoning_efforts(&model).contains(&effort)
        {
            choices.effort = None;
            self.state.notice = Some(format!(
                "{model} does not support reasoning effort '{effort}'; using its default."
            ));
        }
        choices.model = model;
    }

    async fn handle(&mut self, action: Action, notices: &mpsc::Sender<Notice>) -> Result<()> {
        self.state.notice = None;
        let number = self.sessions.current().number;
        match action {
            Action::Mode(mode) => {
                let mut choices = self.selected_choices()?;
                choices.mode = mode;
                self.selected.insert(number, choices);
                Ok(())
            }
            Action::Model(ModelSelection { model, effort }) => {
                let mut choices = self.selected_choices()?;
                let model = self.sessions.resolve_turn_model(
                    model.as_deref(),
                    choices.profile.as_deref(),
                    Some(&choices.model),
                )?;
                if let Some(effort) = effort
                    && !self.sessions.reasoning_efforts(&model).contains(&effort)
                {
                    return Err(
                        format!("{model} does not support reasoning effort '{effort}'.").into(),
                    );
                }
                self.sessions.remember_model_selection(&model);
                choices.model = model;
                choices.effort = effort;
                self.selected.insert(number, choices);
                Ok(())
            }
            Action::Profile(profile) => {
                let mut choices = self.selected_choices()?;
                let model = self.sessions.resolve_turn_model(
                    None,
                    profile.as_deref(),
                    Some(&choices.model),
                )?;
                self.select_model(&mut choices, model);
                choices.profile = profile;
                self.selected.insert(number, choices);
                Ok(())
            }
            Action::Agent(event) => {
                crate::team_bridge::handle(&self.current, &mut self.state.agents, event).await
            }
            Action::CancelTask(id) => cancel_task(&self.current, id),
            Action::WatchAgent(..)
            | Action::SendAgent(..)
            | Action::SendAgentImages(..)
            | Action::AnswerAgent(..)
            | Action::ResumeAgent(..)
            | Action::StopAgent(..)
            | Action::CancelAgentTask(..)
            | Action::ChangeAgentQueue(..)
            | Action::ResolveAgent(..) => self.handle_worker(action, notices).await,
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
                        self.sessions.change_desktop_follow_up(session, id, text)?;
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
                            && matches!(phase, SessionPhase::Idle)
                            && !self.turns.contains_key(&number)
                            && text.trim() == "/continue"
                            && (!self.sessions.desktop_follow_ups(number)?.is_empty()
                                || self.current.pending_input().is_paused())
                        {
                            let pending = self.current.pending_input();
                            if !pending.unconfirmed().is_empty() || pending.question().is_some() {
                                return Err("Review the outstanding question or unconfirmed input before resuming the queue".into());
                            }
                            pending.pause(false);
                            self.live_follow_ups.insert(number);
                            let result = self
                                .continue_pending(
                                    number,
                                    self.current.clone(),
                                    self.applied_choices()?,
                                    true,
                                    notices,
                                )
                                .await;
                            if result.is_err() {
                                self.live_follow_ups.remove(&number);
                            }
                            return result;
                        }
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
                            attachment_command(&self.media, text, &attachments)?
                        }
                    }
                    _ => unreachable!(),
                };
                if matches!(request, SessionCommand::Answer(_) | SessionCommand::Resume) {
                    let owner = self.current.clone();
                    let applied = self.applied_choices()?;
                    let progress = self.progress(number, owner.clone(), notices.clone());
                    let turn = self.sessions.submit_with_mode(request, None, progress)?;
                    self.track(number, turn, "Answer".into(), applied, notices);
                    return Ok(());
                }
                let choices = self.selected_choices()?;
                let has_follow_ups = !self.sessions.desktop_follow_ups(number)?.is_empty();
                if let Some(turns) = self.turns.get(&number) {
                    let pending = self.current.pending_input();
                    let snapshot = self.current.snapshot();
                    if !has_follow_ups
                        && !pending.is_paused()
                        && snapshot.queued_commands.is_empty()
                        && snapshot
                            .active_command
                            .and_then(|id| turns.get(&id))
                            .is_some_and(|turn| turn.stop.is_some() && turn.choices == choices)
                        && matches!(
                            request,
                            SessionCommand::Send(_) | SessionCommand::SendImages { .. }
                        )
                    {
                        let (text, images) = match request {
                            SessionCommand::Send(text) => (text, Vec::new()),
                            SessionCommand::SendImages { text, images } => (text, images),
                            _ => unreachable!(),
                        };
                        pending.push_with_images(
                            agentor_runtime::InputKind::Steer,
                            text,
                            images,
                        )?;
                    } else {
                        self.sessions
                            .queue_desktop_follow_up(number, request, choices)?;
                        if !has_follow_ups && turns.values().any(|receipt| receipt.stop.is_some()) {
                            self.live_follow_ups.insert(number);
                        }
                    }
                    return Ok(());
                }
                if has_follow_ups {
                    // Keep later messages behind the restored FIFO, without
                    // silently restarting work that the operator has not reviewed.
                    self.sessions
                        .queue_desktop_follow_up(number, request, choices)?;
                    return Ok(());
                }
                let owner = self.prepare_message(number, &choices).await?;
                self.start_message(number, owner, request, choices, notices)
            }
            other => self.handle_control(number, other).await,
        }
    }

    async fn prepare_message(
        &mut self,
        number: i64,
        choices: &TurnChoices,
    ) -> Result<SessionHandle> {
        let owner = self
            .sessions
            .change_turn_configuration_with_effort(
                number,
                &choices.model,
                choices.profile.as_deref(),
                choices.effort,
            )
            .await?;
        if number == self.sessions.current().number {
            self.current = owner.clone();
        }
        Ok(owner)
    }

    fn start_message(
        &mut self,
        number: i64,
        owner: SessionHandle,
        request: SessionCommand,
        choices: TurnChoices,
        notices: &mpsc::Sender<Notice>,
    ) -> Result<()> {
        self.enable_wakeup(number, &owner)?;
        if self.sleeping.remove(&number).is_some() {
            owner.cancel_wakeup();
        }
        let preview = match &request {
            SessionCommand::Send(text) | SessionCommand::SendImages { text, .. } => text.clone(),
            _ => "Skill".into(),
        };
        let progress = self.progress(number, owner.clone(), notices.clone());
        let turn = self.sessions.submit_recoverable_for_session(
            number,
            request,
            Some(choices.mode),
            progress,
        )?;
        self.track(number, turn, preview, choices, notices);
        Ok(())
    }

    fn resume_interrupted(&mut self, notices: &mpsc::Sender<Notice>) -> Result<()> {
        let number = self.sessions.current().number;
        let choices = self.applied_choices()?;
        let owner = self.current.clone();
        let progress = self.progress(number, owner.clone(), notices.clone());
        if let Some(turn) = owner.try_resume_interrupted_with_progress(progress)? {
            self.track(
                number,
                turn,
                "Could not continue the interrupted turn".into(),
                choices,
                notices,
            );
        }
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
        let (stop, mut stopping) = oneshot::channel();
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
                signal = &mut stopping => {
                    if matches!(signal, Ok(TurnStop::Suspend)) {
                        turn.suspend_for_reopen();
                    } else {
                        turn.cancel();
                    }
                    turn.wait().await
                }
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
                self.sleeping.remove(&number);
                self.current.cancel_wakeup();
                self.live_follow_ups.remove(&number);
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
                    let _ = stop.send(TurnStop::Cancel);
                }
                return Ok(());
            }
            Action::DismissNotification(target) => self.state.inbox.dismiss(target),
            Action::DismissRecovery(target) => {
                self.dismissed_recovery.insert(target);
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
                self.enabled.remove(&target);
                self.sleeping.remove(&target);
                self.selected.remove(&target);
                self.live_follow_ups.remove(&target);
                self.dismissed_recovery.remove(&target);
                self.activity.remove(&target);
                self.errors.remove(&target);
            }
            Action::Resolve(id, response) => {
                let instance = self.current.snapshot().instance_id;
                self.current
                    .permissions()
                    .resolve_for_session(instance, id, response)?;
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
        let pending = owner.pending_input();
        if owner.phase() != SessionPhase::Idle || pending.question().is_some() {
            return Ok(());
        }
        if !pending.unconfirmed().is_empty() {
            self.live_follow_ups.remove(&number);
            return Ok(());
        }
        if owner.pending_wakeup().is_some() {
            if drain_steering
                && self.sessions.next_desktop_follow_up(number)?.is_none()
                && owner.pending_input().snapshot().1.is_empty()
                && owner.phase() == SessionPhase::Idle
            {
                self.sleeping.insert(number, (owner, choices));
                return Ok(());
            }
            owner.cancel_wakeup();
        }
        if drain_steering && let Some(input) = owner.pending_input().take_next()? {
            let turn = owner.try_submit_pending_with_progress(
                input.id,
                self.progress(number, owner.clone(), notices.clone()),
            )?;
            self.track(number, turn, input.text, choices, notices);
            return Ok(());
        }
        if !self.live_follow_ups.remove(&number) {
            return Ok(());
        }
        let Some(next) = self.sessions.next_desktop_follow_up(number)? else {
            return Ok(());
        };
        if let SessionCommand::SendImages { images, .. } = &next.request {
            for image in images {
                self.media.load(image)?;
            }
        }
        let owner = self.prepare_message(number, &next.choices).await?;
        self.sessions.claim_desktop_follow_up(number, &next)?;
        if let Err(error) = self.start_message(
            number,
            owner,
            next.request.clone(),
            next.choices.clone(),
            notices,
        ) {
            self.sessions.release_desktop_follow_up(number, next)?;
            return Err(error);
        }
        self.live_follow_ups.insert(number);
        Ok(())
    }

    // Wait for any yielded conversation, including those no longer in focus.
    async fn wait_wakeup(&self) -> i64 {
        let mut waits: Vec<_> = self
            .sleeping
            .iter()
            .map(|(&number, (owner, _))| (number, Box::pin(owner.wait_wakeup())))
            .collect();
        std::future::poll_fn(|cx| {
            for (number, wait) in &mut waits {
                if wait.as_mut().poll(cx).is_ready() {
                    return std::task::Poll::Ready(*number);
                }
            }
            std::task::Poll::Pending
        })
        .await
    }

    async fn serve(
        mut self,
        mut actions: mpsc::Receiver<Action>,
        updates: &watch::Sender<State>,
    ) -> Result<()> {
        // Only wake-ups are coalesced. One session subscription tracks the focused
        // snapshot (including task updates after the last foreground turn).
        let (tx, mut rx) = mpsc::channel(1);
        let mut permissions = self
            .current
            .permissions()
            .subscribe_for_session(self.current.snapshot().instance_id);
        self.state.requests = permissions.snapshot();
        let mut context = crate::context_bridge::subscribe(&self.current, &mut self.state.context);
        let mut events = self.current.updates();
        // Workers can finish after the parent stops publishing events.
        let mut team_tick = tokio::time::interval(std::time::Duration::from_millis(500));
        team_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        if self.resume_on_start
            && !actions.is_closed()
            && let Err(error) = self.resume_interrupted(&tx)
        {
            self.errors.insert(
                self.sessions.current().number,
                format!("Could not resume interrupted turn: {error}"),
            );
        }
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
                    let changed = self.refresh_catalog().unwrap_or(false) | self.refresh_agent_chats() | self.refresh_attention();
                    let live_tools = self.current.live_tool_output().into_iter().collect();
                    if !changed && next == self.state.agents && live_tools == self.state.live_tools { continue; }
                    self.state.live_tools = live_tools;
                    self.state.agents = next;
                }
                Some(requests) = permissions.changed()=> self.state.requests=requests,
                action = actions.recv() => {
                    let Some(action) = action else { break };
                    let worker = action.is_worker_chat();
                    self.state.agent_ack_error = None;
                    if !worker { self.errors.remove(&self.sessions.current().number); }
                    if let Err(error) = self.handle(action, &tx).await {
                        if worker { self.state.agent_ack_error = Some(error.to_string()); }
                        else { self.errors.insert(self.sessions.current().number, error.to_string()); }
                    }
                    self.state.ack += 1;
                }
                number = self.wait_wakeup(), if !self.sleeping.is_empty() => {
                    if !actions.is_empty() || actions.is_closed() { continue; }
                    let Some((owner, choices)) = self.sleeping.remove(&number) else { continue };
                    let progress = self.progress(number, owner.clone(), tx.clone());
                    if owner.pending_wakeup().is_none() {
                        self.state.inbox.finished(number, false);
                    } else {
                        match owner.try_submit_wakeup_with_progress(progress) {
                            Ok(turn) => self.track(number, turn, "Wakeup".into(), choices, &tx),
                            Err(error) => {
                                owner.cancel_wakeup();
                                self.errors.insert(number, error.to_string());
                                self.state.inbox.finished(number, true);
                            }
                        }
                    }
                }
                Some(notice) = rx.recv() => {
                    if let Notice::Finished(number, id, completed, mut error) = notice {
                        let Some(receipt) = self.take_receipt(number, id) else { continue };
                        if !self.turns.contains_key(&number) {
                            let drain_steering = completed && receipt.stop.is_some() && !actions.is_closed();
                            if let Ok(owner) = self.agent_owner(number) {
                                if drain_steering {
                                    if let Err(err) = self.continue_pending(number, owner, receipt.choices, true, &tx).await {
                                        self.live_follow_ups.remove(&number);
                                        error = Some(err.to_string());
                                    }
                                } else if error.is_some() || !matches!(owner.phase(), SessionPhase::WaitingForAnswer(_) | SessionPhase::AnswerRecorded(_)) {
                                    self.live_follow_ups.remove(&number);
                                }
                            }
                        }
                        if !self.turns.contains_key(&number) && !self.sleeping.contains_key(&number) && receipt.stop.is_some() {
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
            let next_instance = self.current.snapshot().instance_id;
            if next_instance != instance {
                permissions = self
                    .current
                    .permissions()
                    .subscribe_for_session(next_instance);
                self.state.requests = permissions.snapshot();
                self.state.live_tools = self.current.live_tool_output().into_iter().collect();
                events = self.current.updates();
                context = crate::context_bridge::subscribe(&self.current, &mut self.state.context);
            }
            self.refresh_agent_chats();
            self.publish(updates);
        }
        for (owner, _) in self.sleeping.values() {
            owner.cancel_wakeup();
        }
        for stop in self
            .turns
            .values_mut()
            .flat_map(|turns| turns.values_mut())
            .filter_map(|receipt| receipt.stop.take())
        {
            let _ = stop.send(TurnStop::Suspend);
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
mod queue_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use agentor_protocol::{Question, QuestionId};

    #[test]
    fn saved_recovery_distinguishes_interrupted_turns_and_unknown_actions() {
        use ExternalActionKind as Kind;
        use ExternalActionStatus as Status;

        assert_eq!(recovery_notice(false, []), RecoveryNotice::default());
        assert_eq!(
            recovery_notice(true, []),
            RecoveryNotice {
                interrupted_turns: 1,
                unknown_actions: 0,
            },
        );
        assert_eq!(
            recovery_notice(
                true,
                [
                    (Kind::Turn, Status::OutcomeUnknown),
                    (Kind::ContinueTurn, Status::EffectsUnconfirmed),
                    (Kind::Exec, Status::OutcomeUnknown),
                    (Kind::AgentTurn, Status::EffectsUnconfirmed),
                    (Kind::AgentTurn, Status::NeedsInput),
                    (Kind::Shell, Status::Completed),
                ]
            ),
            RecoveryNotice {
                interrupted_turns: 3,
                unknown_actions: 2,
            },
        );
    }

    fn fixture(project: &Path, home: &Path) -> Result<Project> {
        let config = home.join(".config/agentor");
        std::fs::create_dir_all(&config)?;
        std::fs::write(
            config.join("config.toml"),
            "[defaults]\nmodel='fixture/default'\n[providers.fixture]\ntype='openai-compatible'\nbase_url='http://127.0.0.1:1/v1'\ndiscovery=false\napi_key='fixture'\n[providers.fixture.models.default]\nid='local'\n[providers.fixture.models.other]\nid='other'",
        )?;
        Project::launch(project, Some(home), LaunchSession::New(String::new()))
    }

    #[tokio::test]
    async fn opening_a_folder_starts_one_untitled_session() -> Result<()> {
        let project = tempfile::tempdir()?;
        let home = tempfile::tempdir()?;
        let mut desktop = fixture(project.path(), home.path())?;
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
    async fn new_sessions_remember_the_last_model_pick_without_sending_a_message() -> Result<()> {
        let project = tempfile::tempdir()?;
        let home = tempfile::tempdir()?;
        let mut desktop = fixture(project.path(), home.path())?;
        let original = desktop.sessions.current().number;
        let (tx, _rx) = mpsc::channel(1);
        desktop.handle(Action::Create(String::new()), &tx).await?;
        desktop
            .handle(
                Action::Model(ModelSelection {
                    model: Some("fixture/other".into()),
                    effort: None,
                }),
                &tx,
            )
            .await?;
        assert_eq!(desktop.selected_choices()?.model, "fixture/other");
        assert_eq!(desktop.applied_choices()?.model, "fixture/default");
        desktop.handle(Action::Switch(original), &tx).await?;
        assert_eq!(desktop.selected_choices()?.model, "fixture/default");
        desktop.handle(Action::Create(String::new()), &tx).await?;
        assert_eq!(desktop.applied_choices()?.model, "fixture/other");
        drop(desktop);

        let reopened = Project::launch(
            project.path(),
            Some(home.path()),
            LaunchSession::New(String::new()),
        )?;
        assert_eq!(reopened.applied_choices()?.model, "fixture/other");
        Ok(())
    }

    #[tokio::test]
    async fn yielded_turn_stays_stoppable_across_focus_changes() -> Result<()> {
        let project = tempfile::tempdir()?;
        let home = tempfile::tempdir()?;
        let mut desktop = fixture(project.path(), home.path())?;
        let number = desktop.sessions.current().number;
        let choices = desktop.applied_choices()?;
        desktop
            .sleeping
            .insert(number, (desktop.current.clone(), choices));
        let (tx, _rx) = mpsc::channel(1);
        let (updates, state) = watch::channel(State::default());
        desktop.handle(Action::Create(String::new()), &tx).await?;
        desktop.publish(&updates);
        assert!(!state.borrow().busy);
        assert!(
            state
                .borrow()
                .entries
                .iter()
                .any(|e| e.number == number && e.busy)
        );
        desktop.handle(Action::Switch(number), &tx).await?;
        desktop.publish(&updates);
        assert!(state.borrow().busy);
        desktop.handle(Action::Stop, &tx).await?;
        desktop.publish(&updates);
        assert!(!state.borrow().busy);
        Ok(())
    }

    #[tokio::test]
    async fn recovery_notice_closes_by_hand_and_after_a_new_command() -> Result<()> {
        use std::io::{BufRead, BufReader, Read, Write};
        use std::time::Duration;

        let server = std::net::TcpListener::bind("127.0.0.1:0")?;
        let address = server.local_addr()?;
        let (hold, held) = std::sync::mpsc::channel();
        let fixture = std::thread::spawn(move || -> std::io::Result<()> {
            // The first model request stays open until the client cancels the turn and
            // closes the connection; only then does the second request get a reply.
            for (index, reply) in ["", "fresh reply"].into_iter().enumerate() {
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
                if index == 0 {
                    hold.send(()).unwrap();
                    // Block until the cancelled client drops the socket.
                    let mut scratch = Vec::new();
                    let _ = reader.read_to_end(&mut scratch);
                    continue;
                }
                assert!(String::from_utf8_lossy(&request).contains("review the diff"));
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
        let config = home.path().join(".config/agentor");
        std::fs::create_dir_all(&config)?;
        std::fs::write(
            config.join("config.toml"),
            format!(
                "[defaults]\nmodel='fixture/default'\n[providers.fixture]\ntype='openai-compatible'\nbase_url='http://{address}/v1'\ndiscovery=false\napi_key='fixture'\n[providers.fixture.models.default]\nid='local'"
            ),
        )?;
        let home = Some(home.path());
        let number = {
            let desktop = Project::open(project.path(), home)?;
            let number = desktop.sessions.current().number;
            let (tx, rx) = mpsc::channel(1);
            let (updates, state) = watch::channel(State::default());
            // The client owns the action sender: dropping it closes the channel
            // and lets `serve` finish once the cancelled turn has settled.
            let mut watcher = state.clone();
            let client = async move {
                tx.send(Action::Send("old request".into(), vec![]))
                    .await
                    .unwrap();
                // Wait for the provider request off the runtime so `serve` keeps running.
                tokio::task::spawn_blocking(move || {
                    held.recv_timeout(Duration::from_secs(10)).unwrap()
                })
                .await
                .unwrap();
                tx.send(Action::Stop).await.unwrap();
                let settled = tokio::time::timeout(
                    Duration::from_secs(5),
                    watcher.wait_for(|s| s.ack == 2 && !s.busy),
                )
                .await
                .map_err(|_| "cancelled turn did not settle")?
                .map_err(|_| "worker stopped before the turn settled")?;
                // Stopping a turn reports it as an error in the transcript, as in the app.
                assert!(
                    settled
                        .error
                        .as_deref()
                        .is_some_and(|error| error.contains("turn cancelled")),
                    "{:?}",
                    settled.error
                );
                Ok::<(), String>(())
            };
            let (served, client) = tokio::time::timeout(Duration::from_secs(10), async {
                tokio::join!(desktop.serve(rx, &updates), client)
            })
            .await
            .map_err(|_| "cancelled turn did not settle")?;
            served?;
            client?;
            number
        };

        let mut desktop = Project::launch(project.path(), home, LaunchSession::Resume(number))?;
        let (updates, state) = watch::channel(State::default());
        desktop.publish(&updates);
        assert_eq!(state.borrow().recovery.interrupted_turns, 1);
        assert_eq!(state.borrow().recovery.unknown_actions, 0);
        let (tx, _rx) = mpsc::channel(1);
        desktop.handle(Action::DismissRecovery(number), &tx).await?;
        desktop.publish(&updates);
        assert_eq!(state.borrow().recovery, RecoveryNotice::default());
        // Dismissing is per session and survives switching to another chat and back.
        desktop.handle(Action::Create(String::new()), &tx).await?;
        desktop.handle(Action::Switch(number), &tx).await?;
        desktop.publish(&updates);
        assert_eq!(state.borrow().recovery, RecoveryNotice::default());
        drop(desktop);

        // Without a manual close, the notice goes away once a new command is running.
        let mut desktop = Project::launch(project.path(), home, LaunchSession::Resume(number))?;
        let (updates, state) = watch::channel(State::default());
        desktop.publish(&updates);
        assert_eq!(state.borrow().recovery.interrupted_turns, 1);
        let (tx, rx) = mpsc::channel(1);
        // The client owns the action sender so `serve` can finish after the turn.
        let mut watcher = state.clone();
        let client = async move {
            tx.send(Action::Send("review the diff".into(), vec![]))
                .await
                .unwrap();
            // The notice clears as soon as the new command is running, not when it ends.
            tokio::time::timeout(
                Duration::from_secs(5),
                watcher
                    .wait_for(|s| s.ack == 1 && s.busy && s.recovery == RecoveryNotice::default()),
            )
            .await
            .unwrap()
            .unwrap();
            tokio::time::timeout(
                Duration::from_secs(5),
                watcher.wait_for(|s| !s.busy && s.error.is_none()),
            )
            .await
            .unwrap()
            .unwrap();
        };
        let (served, ()) = tokio::join!(desktop.serve(rx, &updates), async move {
            client.await;
        });
        served?;
        let final_state = state.borrow();
        assert_eq!(final_state.recovery, RecoveryNotice::default());
        assert_eq!(
            final_state.snapshot.as_ref().unwrap().messages.last(),
            Some(&agentor_protocol::DialogueMessage::Agent(
                "fresh reply".into()
            ))
        );
        fixture.join().map_err(|_| "local provider failed")??;
        Ok(())
    }

    #[tokio::test]
    async fn shared_catalog_keeps_cli_mode_and_restores_focus() -> Result<()> {
        let server = std::net::TcpListener::bind("127.0.0.1:0")?;
        let address = server.local_addr()?;
        let (release, gate) = std::sync::mpsc::channel();
        let (second_request, second_arrived) = oneshot::channel();
        let mut second_request = Some(second_request);
        let (release_second, second_response) = std::sync::mpsc::channel();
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
                            assert!(body.contains("До"));
                            second_request.take().unwrap().send(()).unwrap();
                            second_response
                                .recv_timeout(std::time::Duration::from_secs(10))
                                .unwrap();
                        }
                        "second-desktop-reply" => {
                            assert_eq!(json["model"], "second");
                            assert_eq!(json["reasoning_effort"], "high");
                            assert!(
                                body.contains("Review changes") && body.contains("with reviewer")
                            );
                            assert!(!body.contains("without reviewer"));
                        }
                        _ => {
                            assert_eq!(json["model"], "local");
                            assert!(json.get("reasoning_effort").is_none());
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
                let mut body = String::new();
                if reply == "desktop-tools" {
                    let text = serde_json::json!({"choices":[{"index":0,"delta":{"content":"До"},"finish_reason":null}]});
                    body.push_str(&format!("data: {text}\n\n"));
                }
                body.push_str(&format!("data: {chunk}\n\ndata: [DONE]\n\n"));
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
                "[defaults]\nmodel='fixture/default'\n[providers.fixture]\ntype='openai-compatible'\nbase_url='http://{address}/v1'\ndiscovery=false\napi_key='fixture'\n[providers.fixture.models.default]\nid='local'\n[providers.fixture.models.second]\nid='second'\nreasoning_efforts=['high']\n[agents.reviewer]\ninstructions='Review changes'\nmodel='fixture/default'"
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
                    environment: None,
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
                        environment: None,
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
                Action::Model(ModelSelection {
                    model: Some("fixture/second".into()),
                    effort: Some(ReasoningEffort::High),
                }),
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
            tokio::time::timeout(limit, second_arrived)
                .await
                .unwrap()
                .unwrap();
            {
                use agentor_desktop_model::conversation::{Role, Row, ViewModel};
                use agentor_protocol::DialogueMessage;

                let steering = DialogueMessage::User("edited follow-up".into());
                let s = tokio::time::timeout(
                    limit,
                    state.wait_for(|s| {
                        s.snapshot
                            .as_ref()
                            .is_some_and(|snap| snap.messages.contains(&steering))
                    }),
                )
                .await
                .expect("Desktop did not show steering before the second response")
                .unwrap();
                assert!(s.busy);
                let snapshot = s.snapshot.clone().unwrap();
                assert_eq!(
                    &snapshot.messages[2..],
                    &[
                        DialogueMessage::User("continue".into()),
                        DialogueMessage::Agent("До".into()),
                        steering,
                    ]
                );
                assert!(snapshot.partial_answer.is_empty());
                assert!(!s.activity.queued.iter().any(|item| item.id == id));
                assert_eq!(s.activity.queued.len(), 2);

                let mut chat = ViewModel::default();
                chat.activity = s.activity.clone();
                chat.sync(s.current, Some(snapshot), false, 0.);
                let pos = chat
                    .rows
                    .iter()
                    .position(|row| {
                        matches!(row,
                            Row::Message(3, Role::Agent, text) if text == "До"
                        )
                    })
                    .unwrap();
                assert!(matches!(chat.rows[pos + 1], Row::Tool(..)));
                assert!(
                    matches!(&chat.rows[pos + 2], Row::Message(4, Role::User, text)
                    if text == "edited follow-up")
                );
            }
            // Leave the running turn and let it drain its queue out of sight.
            actions.send(Action::Create(String::new())).await.unwrap();
            let temporary = {
                let other = tokio::time::timeout(limit, state.wait_for(|s| s.ack == 11))
                    .await
                    .unwrap()
                    .unwrap();
                assert_ne!(other.current, Some(first));
                assert!(!other.busy);
                assert!(other.entries.iter().any(|e| e.number == first && e.busy));
                other.current.unwrap()
            };
            release_second.send(()).unwrap();
            tokio::time::timeout(
                limit,
                state.wait_for(|s| s.entries.iter().any(|e| e.number == first && !e.busy)),
            )
            .await
            .unwrap()
            .unwrap();
            actions.send(Action::Delete(temporary)).await.unwrap();
            tokio::time::timeout(
                limit,
                state.wait_for(|s| s.ack == 12 && s.current == Some(first) && !s.busy),
            )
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
        assert_eq!(messages.len(), 10);
        assert_eq!(
            messages[4],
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
            [1, 4]
        );
        let (published, restored) = watch::channel(State::default());
        desktop.publish(&published);
        assert_eq!(restored.borrow().activity.steps, final_state.activity.steps);
        fixture.join().map_err(|_| "local provider failed")??;
        let (tx, _) = mpsc::channel(1);
        assert!(
            desktop
                .state
                .models
                .iter()
                .any(|m| m.key == "fixture/default")
        );
        assert!(
            desktop
                .handle(
                    Action::Model(ModelSelection {
                        model: Some("missing/model".into()),
                        effort: None
                    }),
                    &tx
                )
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
            .handle(
                Action::Model(ModelSelection {
                    model: Some("fixture/second".into()),
                    effort: Some(ReasoningEffort::High),
                }),
                &tx,
            )
            .await?;
        let selected = desktop.selected_choices()?;
        assert_eq!(selected.profile.as_deref(), Some("reviewer"));
        assert_eq!(selected.model, "fixture/second");
        assert_eq!(selected.effort, Some(ReasoningEffort::High));
        let saved = desktop.sessions.current().settings.clone();
        assert_eq!(desktop.current.snapshot().messages.len(), 10);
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
        // A single switch also restores a cold session in an already open folder.
        let (requests, rx) = mpsc::channel(2);
        let (updates, mut state) = watch::channel(State::default());
        let expected = original_messages.last().cloned();
        let browse = async move {
            requests.send(Action::Switch(first)).await.unwrap();
            {
                let view = state.wait_for(|s| s.ack == 1).await.unwrap();
                assert_eq!(view.current, Some(first));
                assert!(view.error.is_none());
                assert_eq!(
                    view.snapshot.as_ref().unwrap().messages.last().cloned(),
                    expected
                );
            }
            requests.send(Action::Switch(fork)).await.unwrap();
            let view = state.wait_for(|s| s.ack == 2).await.unwrap();
            assert_eq!(view.current, Some(fork));
            assert!(view.error.is_none());
        };
        let (served, completed) = tokio::join!(
            reopened.serve(rx, &updates),
            tokio::time::timeout(std::time::Duration::from_secs(5), browse)
        );
        completed?;
        served?;
        // Opening a folder at a saved session restores that session on launch.
        let resumed = Project::launch(root, home, LaunchSession::Resume(first))?;
        assert_eq!(resumed.sessions.current().number, first);
        assert_eq!(resumed.current.snapshot().messages, original_messages);
        assert_eq!(resumed.state.entries.len(), 2);
        drop(resumed);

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
