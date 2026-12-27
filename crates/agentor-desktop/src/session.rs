//! One worker owns project focus. Turn receipts live independently of that focus.
use agentor_desktop_model::{
    activity::QueueId,
    composer::{ModelOption, ModelSelection},
    conversation::RecoveryNotice,
};
use agentor_protocol::{
    AnswerQuestion, ImageRef, OperatorCommand, Payload, QuestionAnswer, ReasoningEffort, RecordSeq,
    SessionCommand, SessionPhase, SessionView, TimelineUpdate, TranscriptItem,
};
use agentor_runtime::{
    BootstrapOptions, SessionHandle, SessionSubscription,
    application::SessionServices,
    interactive::{DesktopFollowUp, InteractiveSessions, LaunchSession, TurnChoices},
    saved_sessions::{ExternalActionKind, ExternalActionStatus, Recovery},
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
    root: Option<&Path>,
) -> std::io::Result<SessionCommand> {
    let mut images = Vec::new();
    for attachment in attachments {
        match attachment {
            Attachment::Clipboard(bytes) => images.push(media.store(bytes)?),
            Attachment::File(path) => {
                agentor_runtime::file_mentions::add_file(media, path, &mut text, &mut images)?;
            }
            Attachment::WorkspaceFile(path) => {
                let root = root.ok_or_else(|| std::io::Error::other("No project folder"))?;
                let path = agentor_runtime::file_mentions::resolve_suggestion(root, path)?;
                agentor_runtime::file_mentions::add_file(media, &path, &mut text, &mut images)?;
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
        let command = attachment_command(
            &media,
            "hello".into(),
            &[Attachment::File(file.clone())],
            None,
        )?;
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
            None,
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
                &[Attachment::File(dir.path().to_owned())],
                None
            )
            .is_err()
        );
        assert!(
            attachment_command(
                &media,
                String::new(),
                &[Attachment::File(dir.path().join("missing"))],
                None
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
    NextModel(next_model::Decision),
    /// The decision on a proposed change of the project setting.
    DecideDefaultModel(next_model::Decision),
    /// The operator's own change of the model of new chats.
    ChangeDefaultModel(default_model::Change),
    Send(String, Vec<Attachment>),
    Command(i64, OperatorCommand),
    GrantConfirmedTrust(SessionInstanceId, agentor_protocol::TrustScope),
    #[cfg(test)]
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
    #[cfg(test)]
    Fork(i64, RecordSeq),
    Rewind(i64, RecordSeq, Rewind),
    OpenRewindSource(i64, i64),
    Rename(i64, String),
    Delete(i64),
    Resolve(
        agentor_protocol::PermissionRequestId,
        agentor_protocol::PermissionResponse,
    ),
}

pub enum Rewind {
    Before,
    Through,
    Edit { text: String, images: Vec<ImageRef> },
    EditReply { text: String },
}

#[derive(Clone, Default)]
pub struct State {
    pub media_root: Option<PathBuf>,
    pub instance: Option<SessionInstanceId>,
    pub inbox: agentor_desktop_model::notifications::Inbox,
    pub view: Option<SessionView>,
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
    pub rewind_source: Option<i64>,
    pub entries: Vec<Entry>,
    pub ack: u64,
    pub mode: String,
    pub model: Option<String>,
    pub profile: Option<String>,
    pub models: Vec<ModelOption>,
    pub profiles: Vec<String>,
    pub effort: Option<ReasoningEffort>,
    pub requests: Vec<agentor_protocol::PermissionRequest>,
    /// The one-time model choice of the current session, open or just ended.
    pub offer: Option<next_model::Offer>,
    /// The model of new chats, and a change of it the session's model offers.
    pub default_model: Option<default_model::Props>,
    pub default_model_offer: Option<default_model::Offer>,
    /// The latest message refused before anything was sent.
    pub unsent: Option<Unsent>,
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

pub(crate) struct ModeSelection {
    pub number: i64,
    pub mode: agentor_runtime::PermissionMode,
}

pub fn connect(
    directory: PathBuf,
    selection: LaunchSession,
) -> (
    mpsc::Sender<Action>,
    mpsc::UnboundedSender<ModeSelection>,
    watch::Receiver<State>,
) {
    let (tx, rx) = mpsc::channel(1);
    let (modes, mode_requests) = mpsc::unbounded_channel();
    let (updates, state) = watch::channel(State::default());
    std::thread::spawn(move || {
        let run = || -> Result<()> {
            tokio::runtime::Runtime::new()?.block_on(async {
                let project = Project::launch(
                    &directory,
                    env::home_dir().as_deref(),
                    agentor_runtime::application::user_environment()?,
                    selection,
                )?;
                project
                    .serve_with_modes(rx, Some(mode_requests), &updates)
                    .await
            })
        };
        if let Err(error) = run() {
            updates.send_replace(State {
                error: Some(error.to_string()),
                ..State::default()
            });
        }
    });
    (tx, modes, state)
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

use agentor_desktop_model::activity::{Activity, QueuedMessage};
use agentor_desktop_model::{contracts::Unsent, default_model, next_model};
use agentor_protocol::{CommandId, SettingKey, SettingRequest};
use agentor_runtime::{ProposalDecision, ProposalError, ProposalStatus, StaleReason};

enum Notice {
    Worker,
    Finished(i64, CommandId, TurnEnd),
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

struct TurnEnd {
    completed: bool,
    /// Refused before anything was sent; the message is still the operator's.
    unsent: bool,
    error: Option<String>,
}

enum TurnStop {
    Cancel,
    Suspend,
}

struct Receipt {
    stop: Option<oneshot::Sender<TurnStop>>,
    preview: String,
    choices: TurnChoices,
    /// Kept only for a message that a one-time model may refuse.
    draft: Option<(String, Vec<Attachment>)>,
}

/// The conversation in focus as its subscription delivers it.
struct Feed {
    subscription: SessionSubscription,
    view: SessionView,
    /// What the session left unsettled before it was opened.
    recovery: Recovery,
}

impl Feed {
    fn open(session: &SessionHandle) -> Result<Self> {
        let mut subscription = session.subscribe()?;
        let Some(TimelineUpdate::Timeline(timeline)) = subscription.try_recv()? else {
            return Err("The session did not deliver its timeline".into());
        };
        Ok(Self {
            subscription,
            view: SessionView::from(*timeline),
            recovery: session.recovery()?,
        })
    }

    fn apply(&mut self, update: TimelineUpdate, session: &SessionHandle) -> Result<()> {
        // An attempt may have been settled or reconciled.
        let settled = matches!(&update, TimelineUpdate::Record(record)
            if matches!(record.payload, Payload::Effect(_)));
        self.view.apply(update);
        if settled {
            self.recovery = session.recovery()?;
        }
        Ok(())
    }
}

struct Project {
    feed: Feed,
    sessions: InteractiveSessions,
    trust_database: Option<PathBuf>,
    media: agentor_runtime::media::MediaStore,
    current: SessionHandle,
    turns: HashMap<i64, HashMap<CommandId, Receipt>>,
    enabled: HashMap<i64, SessionInstanceId>,
    sleeping: HashMap<i64, (SessionHandle, TurnChoices)>,
    selected: HashMap<i64, TurnChoices>,
    // A restored FIFO is visible immediately but not armed for dispatch.
    live_follow_ups: HashSet<i64>,
    // Notices the operator closed; they stay closed until the session is reopened.
    dismissed_recovery: HashSet<i64>,
    // Closed model offers the operator has seen.
    dismissed_offers: HashSet<next_model::Target>,
    // Open sessions whose model offer waits for a decision.
    offered: Vec<i64>,
    errors: HashMap<i64, String>,
    state: State,
    catalog_stamp: Option<(i64, u64)>,
    worker_watches: HashMap<Key, worker::Watch>,
}

/// The environment of a test, kept in its own data directory.
#[cfg(test)]
fn test_environment(data: &Path) -> Result<agentor_runtime::application::EnvironmentRoot> {
    Ok(agentor_runtime::application::environment_at(
        agentor_runtime::application::EnvironmentRoot::at(data.join(".test-environment")),
    )?)
}

impl Project {
    #[cfg(test)]
    fn open(directory: &Path, home: Option<&Path>) -> Result<Self> {
        Self::launch(
            directory,
            home,
            test_environment(home.unwrap_or(directory))?,
            LaunchSession::Default,
        )
    }

    /// `environment` is the Agentor Environment holding the sessions; the
    /// caller chooses it, so a test never reaches the user's own.
    fn launch(
        directory: &Path,
        home: Option<&Path>,
        environment: agentor_runtime::application::EnvironmentRoot,
        selection: LaunchSession,
    ) -> Result<Self> {
        let (policy, trust_database) =
            agentor_runtime::application::interactive_policy(directory, home, false, None, false)?;
        let (sessions, view) = InteractiveSessions::launch(
            BootstrapOptions {
                directory,
                home,
                config_path: None,
                profile: None,
                policy,
            },
            SessionServices {
                environment: Some(environment),
                client: agentor_runtime::ClientKind::Desktop,
                ..SessionServices::default()
            },
            None,
            policy.workspace_trust() != agentor_runtime::WorkspaceTrust::Untrusted,
            selection,
        )?;
        let mut project = Self {
            feed: Feed::open(&view.session)?,
            sessions,
            trust_database,
            media: agentor_runtime::media::MediaStore::new(view.workspace.root()),
            current: view.session,
            turns: HashMap::new(),
            enabled: HashMap::new(),
            sleeping: HashMap::new(),
            selected: HashMap::new(),
            live_follow_ups: HashSet::new(),
            dismissed_recovery: HashSet::new(),
            dismissed_offers: HashSet::new(),
            offered: Vec::new(),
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
            return Ok(TurnChoices {
                mode: self.sessions.mode(),
                ..choices.clone()
            });
        }
        self.applied_choices()
    }

    fn applied_choices(&self) -> Result<TurnChoices> {
        Ok(TurnChoices {
            mode: self.sessions.mode(),
            model: self.sessions.model().ok_or("No selected model")?.to_owned(),
            model_source: self.sessions.model_source(),
            profile: self.sessions.profile().map(str::to_owned),
            effort: self.sessions.reasoning_effort(),
        })
    }

    fn enable_wakeup(&mut self, number: i64, session: &SessionHandle) -> Result<()> {
        let instance = session.instance_id();
        if self.enabled.get(&number) != Some(&instance) && session.phase() == SessionPhase::Idle {
            session.enable_wakeup()?;
            self.enabled.insert(number, instance);
            self.sleeping.remove(&number);
        }
        Ok(())
    }

    fn refresh(&mut self) -> Result<()> {
        self.enable_wakeup(self.sessions.current().number, &self.current.clone())?;
        self.sessions.update_models();
        self.sync_models();
        self.refresh_catalog()?;
        Ok(())
    }

    fn sync_models(&mut self) {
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
        self.refresh_default_model();
    }

    fn refresh_catalog(&mut self) -> Result<bool> {
        let stamp = self.sessions.catalog_stamp()?;
        if self.catalog_stamp == Some(stamp) {
            return Ok(false);
        }
        let default_changed = self.refresh_default_model();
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
            return Ok(default_changed);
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

    /// Brings the feed to what the session has written by now.
    fn follow(&mut self) -> Result<()> {
        if self.feed.view.state.instance_id != self.current.instance_id() {
            self.feed = Feed::open(&self.current)?;
        }
        while let Some(update) = self.feed.subscription.try_recv()? {
            self.feed.apply(update, &self.current)?;
        }
        Ok(())
    }

    fn publish(&mut self, updates: &watch::Sender<State>) {
        let current = self.sessions.current().number;
        if self.state.current != Some(current) {
            self.state.rewind_source = self.sessions.rewind_source(current).ok().flatten();
            self.state.agents = Default::default();
            self.state.live_tools = self.current.live_tool_output().into_iter().collect();
        }
        self.state.current = Some(current);
        self.state.instance = Some(self.current.instance_id());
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
        // The queue is read first: a message moves from it to the transcript.
        let (_, pending) = self.current.queued_input();
        if let Err(error) = self.follow() {
            self.state.error.get_or_insert_with(|| error.to_string());
        }
        let view = self.feed.view.clone();
        let mut waiting = HashMap::new();
        for (number, session) in self.sessions.background_sessions() {
            waiting.insert(
                number,
                matches!(session.phase(), SessionPhase::WaitingForAnswer(_)),
            );
        }
        waiting.insert(
            current,
            matches!(view.state.phase, SessionPhase::WaitingForAnswer(_)),
        );
        for r in &self.state.attention {
            waiting.insert(r.owner, true);
        }
        if !self.state.requests.is_empty() {
            waiting.insert(current, true);
        }
        self.state.offer = self.offer();
        self.state.default_model_offer = self.default_model_offer();
        let candidate = self.default_candidate();
        if let Some(default) = &mut self.state.default_model {
            default.candidate = candidate;
        }
        self.offered = self.pending_offers();
        for &number in &self.offered {
            waiting.insert(number, true);
        }
        for entry in &mut self.state.entries {
            entry.busy =
                self.turns.contains_key(&entry.number) || self.sleeping.contains_key(&entry.number);
            entry.waiting = waiting.get(&entry.number).copied().unwrap_or(false);
        }
        self.state.inbox.sync(current, &self.state.entries);
        let mut state = self.state.clone();
        state.activity.working = state.busy;
        state.activity.waiting_permission = !state.requests.is_empty();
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
        state.tasks = agentor_desktop_model::tasks::Props::new(&view.state, |id| {
            self.current.process_label(id)
        });
        state.recovery = if self.dismissed_recovery.contains(&current) {
            RecoveryNotice::default()
        } else {
            // A command accepted since opening supersedes the cancelled turn that
            // was on record at open. Unknown tool outcomes stay until reviewed.
            let interrupted = !self.current.turn_started_after_open();
            recovery_notice(
                interrupted && self.feed.recovery.latest_turn_cancelled,
                self.feed
                    .recovery
                    .unsettled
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
        state.view = Some(view);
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

    fn select_model(
        &mut self,
        choices: &mut TurnChoices,
        (model, source): (String, agentor_runtime::ModelSource),
    ) {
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
        choices.model_source = source;
    }

    /// The current session's model offer, unless there is nothing to show or
    /// its end was already seen.
    fn offer(&self) -> Option<next_model::Offer> {
        let number = self.sessions.current().number;
        let title = self
            .state
            .entries
            .iter()
            .find(|entry| entry.number == number)
            .map(|entry| entry.title.clone())
            .unwrap_or_default();
        let offer = next_model::Offer::new(
            self.current.instance_id(),
            title,
            self.current.model_proposal()?,
        );
        (offer.card().is_some() && !self.dismissed_offers.contains(&offer.target)).then_some(offer)
    }

    fn default_model_offer(&self) -> Option<default_model::Offer> {
        let offer =
            default_model::Offer::new(self.current.instance_id(), self.current.setting_proposal()?);
        (offer.card().is_some() && !self.dismissed_offers.contains(&offer.target)).then_some(offer)
    }

    /// The selected model, if the project may keep it: the runtime accepts
    /// only models of the connection this conversation runs on.
    fn default_candidate(&self) -> Option<String> {
        let connection = |key: &str| key.split_once('/').map(|(name, _)| name.to_owned());
        let running = connection(self.sessions.model()?)?;
        let selected = self.selected_choices().ok()?.model;
        (connection(&selected)? == running).then_some(selected)
    }

    /// Reads the project setting again; another client may have changed it.
    fn refresh_default_model(&mut self) -> bool {
        let next = match self.current.setting(SettingKey::ConversationDefaultModel) {
            Ok(state) => Some(default_model::Props {
                saved: state.stored,
                available: state.available,
                candidate: self.default_candidate(),
            }),
            Err(_) => None,
        };
        let changed = next != self.state.default_model;
        self.state.default_model = next;
        changed
    }

    fn change_default_model(&mut self, change: default_model::Change) -> Result<()> {
        let key = SettingKey::ConversationDefaultModel;
        let request = match change {
            default_model::Change::Set(value) => SettingRequest::Set { value },
            default_model::Change::Reset => SettingRequest::Reset {},
        };
        if let Some(changed) = self.current.change_setting(key, &request)? {
            self.state.notice = Some(default_model::saved_notice(
                &changed,
                self.current.setting(key).ok().as_ref(),
            ));
        }
        self.refresh_default_model();
        Ok(())
    }

    /// Saves or refuses the change shown in this session's card.
    fn decide_default_model(&mut self, decision: next_model::Decision) -> Result<()> {
        use next_model::Choice;
        let next_model::Decision { target, choice } = decision;
        if self.current.instance_id() != target.instance {
            return Err("This offer belongs to another session".into());
        }
        let answer = match choice {
            Choice::Save => ProposalDecision::Accept,
            Choice::Decline => ProposalDecision::Reject,
            Choice::Dismiss => {
                self.dismissed_offers.insert(target);
                return Ok(());
            }
            Choice::Use | Choice::Keep | Choice::Cancel => {
                return Err("This offer has no such choice".into());
            }
        };
        self.current.resolve_setting(&target.proposal, answer)?;
        self.refresh_default_model();
        Ok(())
    }

    fn pending_offers(&self) -> Vec<i64> {
        self.sessions
            .background_sessions()
            .into_iter()
            .chain([(self.sessions.current().number, self.current.clone())])
            .filter(|(_, session)| {
                session
                    .model_proposal()
                    .is_some_and(|proposal| proposal.status == ProposalStatus::Pending)
                    || session
                        .setting_proposal()
                        .is_some_and(|proposal| proposal.status == ProposalStatus::Pending)
            })
            .map(|(number, _)| number)
            .collect()
    }

    /// The operator's decision goes to the runtime only, and only to the
    /// session instance whose offer was shown.
    fn decide_model(&mut self, number: i64, decision: next_model::Decision) -> Result<()> {
        use next_model::Choice;
        let target = decision.target;
        if self.current.instance_id() != target.instance {
            return Err("This model offer belongs to another session".into());
        }
        let id = &target.proposal;
        match decision.choice {
            Choice::Use => {
                // The durable queue is the client's: the runtime does not see it.
                if !self.sessions.desktop_follow_ups(number)?.is_empty() {
                    return Err(ProposalError::Busy.into());
                }
                let selected = self.selected_choices()?;
                self.note_selection(&self.applied_choices()?, &selected);
                self.current
                    .resolve_proposal(id, ProposalDecision::Accept)?;
            }
            Choice::Keep => {
                self.current
                    .resolve_proposal(id, ProposalDecision::Reject)?;
            }
            Choice::Cancel => {
                self.current.cancel_proposal(id)?;
            }
            Choice::Dismiss => {
                self.dismissed_offers.insert(target);
            }
            Choice::Save | Choice::Decline => {
                return Err("This offer has no such choice".into());
            }
        }
        Ok(())
    }

    /// A selection applies with the next message, which would then meet other
    /// conditions than the offer was made under: the offer ends at once.
    fn note_selection(&self, before: &TurnChoices, after: &TurnChoices) {
        let reason = if before.model != after.model || before.effort != after.effort {
            StaleReason::ModelChanged
        } else if before != after {
            StaleReason::ConditionsChanged
        } else {
            return;
        };
        self.current.invalidate_proposal(reason);
    }

    fn select(&mut self, number: i64, choices: TurnChoices) -> Result<()> {
        self.note_selection(&self.selected_choices()?, &choices);
        self.selected.insert(number, choices);
        Ok(())
    }

    fn change_mode(&mut self, ModeSelection { number, mode }: ModeSelection) -> Result<()> {
        self.sessions.change_mode_for_session(number, mode)?;
        if let Some((_, choices)) = self.sleeping.get_mut(&number) {
            choices.mode = mode;
        }
        Ok(())
    }

    async fn handle(&mut self, action: Action, notices: &mpsc::Sender<Notice>) -> Result<()> {
        self.state.notice = None;
        let number = self.sessions.current().number;
        match action {
            Action::Command(target, command) => {
                if target != number {
                    return Err("Session changed".into());
                }
                let refreshed_models = command == OperatorCommand::RefreshModels;
                let result = agentor_runtime::operator_commands::execute(
                    command,
                    &self.current,
                    Some(&mut self.sessions),
                )
                .await?;
                if refreshed_models {
                    self.sync_models();
                }
                self.state.notice = Some(result);
                Ok(())
            }
            Action::GrantConfirmedTrust(target, scope) => {
                if target != self.current.instance_id() {
                    return Err("Session changed".into());
                }
                self.state.notice =
                    Some(agentor_runtime::operator_commands::grant_confirmed_trust(
                        scope,
                        &self.current,
                        &mut self.sessions,
                        self.trust_database.as_deref(),
                    )?);
                Ok(())
            }
            #[cfg(test)]
            Action::Mode(mode) => self.change_mode(ModeSelection { number, mode }),
            Action::Model(ModelSelection { model, effort }) => {
                let mut choices = self.selected_choices()?;
                let (model, source) = self.sessions.resolve_turn_model(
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
                choices.model_source = source;
                choices.effort = effort;
                self.select(number, choices)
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
                self.select(number, choices)
            }
            Action::Agent(event) => {
                crate::team_bridge::handle(&self.current, &mut self.state.agents, event).await
            }
            Action::CancelTask(id) => cancel_task(&self.current, id),
            Action::NextModel(decision) => self.decide_model(number, decision),
            Action::DecideDefaultModel(decision) => self.decide_default_model(decision),
            Action::ChangeDefaultModel(change) => self.change_default_model(change),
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
                let mut draft = None;
                let request = match action {
                    Action::Answer(answer) => SessionCommand::Answer(answer),
                    Action::Send(text, attachments) => {
                        draft = Some((text.clone(), attachments.clone()));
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
                            attachment_command(
                                &self.media,
                                text,
                                &attachments,
                                self.state.media_root.as_deref(),
                            )?
                        }
                    }
                    _ => unreachable!(),
                };
                if matches!(request, SessionCommand::Answer(_) | SessionCommand::Resume) {
                    let applied = self.applied_choices()?;
                    let turn = self.sessions.submit_with_mode(request, None)?;
                    self.track(number, turn, "Answer".into(), applied, notices);
                    return Ok(());
                }
                let choices = self.selected_choices()?;
                let has_follow_ups = !self.sessions.desktop_follow_ups(number)?.is_empty();
                let once = self
                    .current
                    .model_proposal()
                    .filter(|proposal| proposal.status == ProposalStatus::Accepted)
                    .filter(|_| {
                        matches!(
                            request,
                            SessionCommand::Send(_) | SessionCommand::SendImages { .. }
                        )
                    });
                // The current answer stays on its model, so neither steering it
                // nor queueing behind it can use the choice.
                if let Some(proposal) = &once
                    && (has_follow_ups || self.turns.contains_key(&number))
                {
                    return Err(format!(
                        "Wait for the current answer: {} takes the next message. Or cancel the choice.",
                        proposal.to
                    )
                    .into());
                }
                if let Some(turns) = self.turns.get(&number) {
                    let pending = self.current.pending_input();
                    let state = self.current.state();
                    if !has_follow_ups
                        && !pending.is_paused()
                        && state.queued_commands.is_empty()
                        && state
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
                let id = self.start_message(number, owner, request, choices, notices)?;
                if once.is_some()
                    && let Some(receipt) = self
                        .turns
                        .get_mut(&number)
                        .and_then(|turns| turns.get_mut(&id))
                {
                    receipt.draft = draft;
                }
                Ok(())
            }
            other => self.handle_control(number, other, notices).await,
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
                (&choices.model, choices.model_source),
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
        mut choices: TurnChoices,
        notices: &mpsc::Sender<Notice>,
    ) -> Result<CommandId> {
        // A follow-up can have been queued before a permission change. Its
        // model choices still apply, but it must not restore an older policy.
        choices.mode = owner.permission_policy()?.mode();
        self.enable_wakeup(number, &owner)?;
        // How an earlier offer ended is old news once another message starts.
        if let Some(proposal) = owner.model_proposal()
            && !proposal.status.is_open()
        {
            self.dismissed_offers.insert(next_model::Target {
                instance: owner.instance_id(),
                proposal: proposal.proposal_id,
            });
        }
        if self.sleeping.remove(&number).is_some() {
            owner.cancel_wakeup();
        }
        let preview = match &request {
            SessionCommand::Send(text) | SessionCommand::SendImages { text, .. } => text.clone(),
            _ => "Skill".into(),
        };
        let turn = self
            .sessions
            .submit_recoverable_for_session(number, request, None)?;
        let id = turn.id();
        self.track(number, turn, preview, choices, notices);
        Ok(id)
    }

    fn resume_interrupted(&mut self, notices: &mpsc::Sender<Notice>) -> Result<()> {
        self.resume_session(
            self.sessions.current().number,
            &self.current.clone(),
            notices,
        )
    }

    fn resume_session(
        &mut self,
        number: i64,
        owner: &SessionHandle,
        notices: &mpsc::Sender<Notice>,
    ) -> Result<()> {
        if self.turns.contains_key(&number) || owner.phase() != SessionPhase::Idle {
            return Ok(());
        }
        let choices = self.sessions.turn_choices_for(number)?;
        if let Some(turn) = owner.try_resume_interrupted()? {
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
                draft: None,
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
                    TurnEnd {
                        completed: matches!(
                            &result,
                            Ok(agentor_protocol::CommandResult::Completed {
                                finish_reason: agentor_protocol::FinishReason::Stop,
                                ..
                            })
                        ),
                        unsent: matches!(&result, Err(agentor_runtime::RuntimeError::NextModel(_))),
                        error: result.err().map(|e| e.to_string()),
                    },
                ))
                .await;
        });
    }

    async fn handle_control(
        &mut self,
        number: i64,
        action: Action,
        notices: &mpsc::Sender<Notice>,
    ) -> Result<()> {
        match action {
            Action::Stop => {
                self.sleeping.remove(&number);
                self.current.cancel_wakeup();
                self.live_follow_ups.remove(&number);
                let state = self.current.state();
                if let Some(id) = state
                    .active_command
                    .or_else(|| state.queued_commands.first().copied())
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
            Action::Switch(target) => {
                self.current = self.sessions.switch(target)?.session;
                self.refresh()?;
                return self.resume_interrupted(notices);
            }
            #[cfg(test)]
            Action::Fork(source, through) => {
                self.current = self.sessions.fork_at(source, through)?.session
            }
            Action::Rewind(source, anchor, rewind) => {
                return self.rewind(number, source, anchor, rewind, notices);
            }
            Action::OpenRewindSource(branch, source) => {
                if branch != number || self.sessions.rewind_source(branch)? != Some(source) {
                    return Err("The rewind branch changed".into());
                }
                self.current = self.sessions.switch(source)?.session;
                // Returning to the source is navigation, not a request to resume it.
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
                self.errors.remove(&target);
            }
            Action::Resolve(id, response) => {
                let instance = self.current.instance_id();
                self.current
                    .permissions()
                    .resolve_for_session(instance, id, response)?;
                return Ok(());
            }
            _ => unreachable!(),
        }
        self.refresh()
    }

    fn rewind(
        &mut self,
        number: i64,
        source: i64,
        anchor: RecordSeq,
        rewind: Rewind,
        notices: &mpsc::Sender<Notice>,
    ) -> Result<()> {
        if source != number {
            return Err("Session changed".into());
        }
        let through = matches!(&rewind, Rewind::Through);
        let mut edited_reply = None;
        let request = match rewind {
            Rewind::Before | Rewind::Through => None,
            Rewind::EditReply { text } => {
                edited_reply = Some(text);
                None
            }
            Rewind::Edit { text, images } => {
                // Verify the editor still names a saved user message and the same attachments.
                let transcript = self.current.transcript()?;
                let Some(entry) = transcript
                    .entries()
                    .iter()
                    .find(|entry| entry.seq == anchor)
                else {
                    return Err("The saved message is no longer available".into());
                };
                if !matches!(&entry.item, TranscriptItem::User { images: saved, .. } if saved == &images)
                {
                    return Err("The saved message or its attachments changed".into());
                }
                if images.is_empty() && text.trim().is_empty() {
                    return Err("Enter a message before continuing".into());
                }
                for image in &images {
                    self.media.load(image)?;
                }
                // This is a replacement message, never a slash command.
                Some(if images.is_empty() {
                    SessionCommand::Send(text)
                } else {
                    SessionCommand::SendImages { text, images }
                })
            }
        };
        self.current = match edited_reply {
            Some(text) => self.sessions.rewind_edit_reply(source, anchor, text)?,
            None => self.sessions.rewind_at(source, anchor, through)?,
        }
        .session;
        let branch = self.sessions.current().number;
        let result = self.refresh().and_then(|()| {
            if let Some(request) = request {
                let choices = self.sessions.turn_choices_for(branch)?;
                self.start_message(branch, self.current.clone(), request, choices, notices)?;
            }
            Ok(())
        });
        if result.is_err()
            && let Ok(original) = self.sessions.switch(source)
        {
            // Preserve the open editor on synchronous submission errors. The
            // saved, unused branch can still be opened from the session list.
            self.current = original.session;
        }
        result
    }

    fn take_receipt(&mut self, number: i64, id: CommandId) -> Option<Receipt> {
        let turns = self.turns.get_mut(&number)?;
        let receipt = turns.remove(&id)?;
        if turns.is_empty() {
            self.turns.remove(&number);
        }
        Some(receipt)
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
            let turn = owner.try_submit_pending(input.id)?;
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
    async fn wait_wakeup(sleeping: &HashMap<i64, (SessionHandle, TurnChoices)>) -> i64 {
        let mut waits: Vec<_> = sleeping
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

    #[cfg(test)]
    async fn serve(
        self,
        actions: mpsc::Receiver<Action>,
        updates: &watch::Sender<State>,
    ) -> Result<()> {
        self.serve_with_modes(actions, None, updates).await
    }

    async fn serve_with_modes(
        mut self,
        mut actions: mpsc::Receiver<Action>,
        mut modes: Option<mpsc::UnboundedReceiver<ModeSelection>>,
        updates: &watch::Sender<State>,
    ) -> Result<()> {
        // Only wake-ups are coalesced. One session subscription tracks the focused
        // snapshot (including task updates after the last foreground turn).
        let (tx, mut rx) = mpsc::channel(1);
        let mut permissions = self
            .current
            .permissions()
            .subscribe_for_session(self.current.instance_id());
        self.state.requests = permissions.snapshot();
        let mut context = crate::context_bridge::subscribe(&self.current, &mut self.state.context);
        let mut proposals = self.current.subscribe_model_proposal();
        let mut settings = self.current.subscribe_setting_proposal();
        // Workers can finish after the parent stops publishing events.
        let mut team_tick = tokio::time::interval(std::time::Duration::from_millis(500));
        team_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        if !actions.is_closed() {
            if let Err(error) = self.resume_interrupted(&tx) {
                self.errors.insert(
                    self.sessions.current().number,
                    format!("Could not resume interrupted turn: {error}"),
                );
            }
            match self.sessions.background_recovery_candidates() {
                Ok(candidates) => {
                    for number in candidates {
                        if actions.is_closed() {
                            break;
                        }
                        let result = self.sessions.open_for_recovery(number).and_then(|view| {
                            self.enable_wakeup(number, &view.session)?;
                            self.resume_session(number, &view.session, &tx)
                        });
                        if let Err(error) = result {
                            self.errors.insert(
                                number,
                                format!("Could not resume interrupted turn: {error}"),
                            );
                        }
                    }
                }
                Err(error) => {
                    self.state.notice = Some(format!(
                        "Could not check saved sessions for recovery: {error}"
                    ))
                }
            }
        }
        self.publish(updates);
        loop {
            let instance = self.current.instance_id();
            tokio::select! {
                // The rest of a burst is read when the state is published.
                Ok(Some(update)) = self.feed.subscription.recv() => {
                    if let Err(error) = self.feed.apply(update, &self.current) {
                        self.errors.insert(self.sessions.current().number, error.to_string());
                    }
                }
                Ok(()) = proposals.changed() => { proposals.borrow_and_update(); }
                Ok(()) = settings.changed() => { settings.borrow_and_update(); }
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
                    // The offer's term runs, and other sessions make offers, without an event here.
                    let offers = self.offer() != self.state.offer
                        || self.default_model_offer() != self.state.default_model_offer
                        || self.pending_offers() != self.offered;
                    if !changed && !offers && next == self.state.agents && live_tools == self.state.live_tools { continue; }
                    self.state.live_tools = live_tools;
                    self.state.agents = next;
                }
                Some(requests) = permissions.changed()=> self.state.requests=requests,
                selection = async {
                    match &mut modes {
                        Some(modes) => modes.recv().await,
                        None => std::future::pending().await,
                    }
                } => {
                    if let Some(selection) = selection {
                        let number = selection.number;
                        if let Err(error) = self.change_mode(selection) {
                            self.errors.insert(number, error.to_string());
                        }
                    } else {
                        modes = None;
                    }
                }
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
                number = Self::wait_wakeup(&self.sleeping), if !self.sleeping.is_empty() => {
                    if !actions.is_empty() || actions.is_closed() { continue; }
                    let Some((owner, choices)) = self.sleeping.remove(&number) else { continue };
                    if owner.pending_wakeup().is_none() {
                        self.state.inbox.finished(number, false);
                    } else {
                        match owner.try_submit_wakeup() {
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
                    if let Notice::Finished(number, id, TurnEnd { completed, unsent, mut error }) = notice {
                        let Some(mut receipt) = self.take_receipt(number, id) else { continue };
                        if unsent && let Some((text, attachments)) = receipt.draft.take() {
                            let sequence = self.state.unsent.as_ref().map_or(0, |last| last.sequence) + 1;
                            self.state.unsent = Some(Unsent { sequence, session: number, text, attachments });
                        }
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
            let next_instance = self.current.instance_id();
            if next_instance != instance {
                permissions = self
                    .current
                    .permissions()
                    .subscribe_for_session(next_instance);
                self.state.requests = permissions.snapshot();
                self.state.live_tools = self.current.live_tool_output().into_iter().collect();
                proposals = self.current.subscribe_model_proposal();
                settings = self.current.subscribe_setting_proposal();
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
            if let Some(Notice::Finished(number, id, _)) = rx.recv().await {
                self.take_receipt(number, id);
            }
        }
        let sessions = self.sessions.open_sessions();
        SessionHandle::shutdown_tasks(&sessions, std::time::Duration::from_secs(5)).await?;
        for session in sessions {
            session.runtime().close_session(&session)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod next_model_tests;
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
        Project::launch(
            project,
            Some(home),
            test_environment(home)?,
            LaunchSession::New(String::new()),
        )
    }

    #[tokio::test]
    async fn trust_commands_do_not_grant_without_confirmation() -> Result<()> {
        use agentor_protocol::{TrustCommand, TrustScope};
        use agentor_runtime::{WorkspaceTrust, application::workspace_trust};

        let project = tempfile::tempdir()?;
        let home = tempfile::tempdir()?;
        let mut desktop = fixture(project.path(), home.path())?;
        let (tx, _rx) = mpsc::channel(1);
        let target = desktop.sessions.current().number;
        let instance = desktop.current.instance_id();
        let original_mode = desktop.current.permission_policy()?.mode();

        desktop
            .handle(
                Action::Command(target, OperatorCommand::Trust(TrustCommand::Status)),
                &tx,
            )
            .await?;
        assert!(
            desktop
                .state
                .notice
                .as_deref()
                .unwrap()
                .contains("undecided")
        );
        assert!(
            desktop
                .handle(
                    Action::Command(
                        target,
                        OperatorCommand::Trust(TrustCommand::Grant(TrustScope::Session))
                    ),
                    &tx
                )
                .await
                .is_err()
        );
        assert_eq!(
            desktop.current.permission_policy()?.workspace_trust(),
            WorkspaceTrust::Undecided
        );

        desktop
            .handle(
                Action::GrantConfirmedTrust(instance, TrustScope::Session),
                &tx,
            )
            .await?;
        assert!(
            desktop
                .state
                .notice
                .as_deref()
                .unwrap()
                .contains("trusted (session)")
        );
        let database = desktop.trust_database.clone().unwrap();
        assert_eq!(
            workspace_trust(project.path(), &database)?,
            WorkspaceTrust::Undecided
        );
        assert_eq!(desktop.current.permission_policy()?.mode(), original_mode);
        assert!(desktop.current.transcript()?.is_empty());

        desktop
            .handle(
                Action::GrantConfirmedTrust(instance, TrustScope::Workspace),
                &tx,
            )
            .await?;
        assert!(
            desktop
                .state
                .notice
                .as_deref()
                .unwrap()
                .contains("trusted (workspace)")
        );
        assert_eq!(
            workspace_trust(project.path(), &database)?,
            WorkspaceTrust::Trusted
        );
        assert_eq!(desktop.current.permission_policy()?.mode(), original_mode);
        assert!(desktop.current.transcript()?.is_empty());
        Ok(())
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
        assert!(desktop.current.transcript()?.is_empty());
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
        assert!(desktop.current.transcript()?.is_empty());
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
            test_environment(home.path())?,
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
        // The recovery notice is read from the session's tape.
        let environment = test_environment(home.path())?;
        let home = Some(home.path());
        let number = {
            let desktop = Project::launch(
                project.path(),
                home,
                environment.clone(),
                LaunchSession::Default,
            )?;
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

        let mut desktop = Project::launch(
            project.path(),
            home,
            environment.clone(),
            LaunchSession::Resume(number),
        )?;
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
        let mut desktop = Project::launch(
            project.path(),
            home,
            environment,
            LaunchSession::Resume(number),
        )?;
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
            final_state.view.as_ref().unwrap().transcript.last_reply(),
            Some("fresh reply")
        );
        fixture.join().map_err(|_| "local provider failed")??;
        Ok(())
    }

    #[tokio::test]
    async fn a_worker_chat_follows_its_own_records() -> Result<()> {
        use agentor_protocol::DialogueMessage;
        use agentor_runtime::team::AgentInstanceId;
        let project = tempfile::tempdir()?;
        let home = tempfile::tempdir()?;
        let mut desktop = fixture(project.path(), home.path())?;
        let owner = desktop.current.clone();
        owner.create_team("Review", None, None, None)?;
        let id = AgentInstanceId("worker".into());
        owner.coordination().open(
            id.clone(),
            BootstrapOptions {
                directory: project.path(),
                home: Some(home.path()),
                config_path: None,
                profile: None,
                policy: agentor_runtime::read_only_policy(),
            },
            None,
        )?;
        let key = Key {
            owner: desktop.sessions.current().number,
            id: id.0.clone(),
        };
        let (tx, mut rx) = mpsc::channel(1);
        desktop
            .handle(Action::WatchAgent(key.clone(), true), &tx)
            .await?;
        assert!(desktop.refresh_agent_chats());
        let chat = &desktop.state.agent_chats[&key];
        assert!(chat.available && chat.view.as_ref().unwrap().transcript.is_empty());

        // The provider does not answer; the accepted prompt is on record.
        let instance = desktop.worker_watches[&key].instance();
        desktop
            .handle(
                Action::SendAgent(key.clone(), instance, "review".into()),
                &tx,
            )
            .await?;
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                rx.recv().await.unwrap();
                desktop.refresh_agent_chats();
                let view = desktop.state.agent_chats[&key].view.clone().unwrap();
                if view.transcript.messages() == [DialogueMessage::User("review".into())] {
                    break;
                }
            }
        })
        .await?;
        assert!(desktop.current.transcript()?.is_empty());

        desktop
            .handle(Action::StopAgent(key.clone(), instance), &tx)
            .await?;
        owner.coordination().close(&id)?;
        assert!(desktop.refresh_agent_chats());
        let chat = &desktop.state.agent_chats[&key];
        assert!(!chat.available && chat.view.is_some());
        Ok(())
    }

    /// The saved settings, whichever record they were last written in.
    fn settings(sessions: &InteractiveSessions) -> Option<serde_json::Value> {
        let (_, value) = sessions.current().settings.as_ref()?;
        Some(value.clone())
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
        let data = home.path();
        let home = Some(data);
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
                },
                SessionServices {
                    environment: Some(test_environment(data)?),
                    ..SessionServices::default()
                },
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
        let initial = settings(&original);
        drop(original);

        let dir = crate::projects::canonical_project(root)?;
        let registry = crate::projects::Registry::open(&config).map_err(|e| e.to_string())?;
        registry.register(&dir).map_err(|e| e.to_string())?;
        drop(registry);
        let paths = crate::projects::Registry::open(&config)
            .and_then(|db| db.folders())
            .map_err(|e| e.to_string())?;
        assert_eq!(paths, [dir]);
        let group =
            crate::projects::group(&test_environment(data)?, paths.into_iter().next().unwrap());
        assert_eq!(group.entries.len(), 1);
        assert_eq!(group.entries[0].number, first);

        let mut desktop = Project::open(root, home)?;
        assert_eq!(desktop.current.permission_policy()?.mode(), elevated);
        assert_eq!(desktop.current.transcript()?.messages().len(), 2);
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
                use agentor_desktop_model::conversation::{Row, ViewModel};
                use agentor_protocol::{DialogueMessage, TranscriptItem};

                let steering = DialogueMessage::User("edited follow-up".into());
                let s = tokio::time::timeout(
                    limit,
                    state.wait_for(|s| {
                        s.view
                            .as_ref()
                            .is_some_and(|view| view.transcript.messages().contains(&steering))
                    }),
                )
                .await
                .expect("Desktop did not show steering before the second response")
                .unwrap();
                assert!(s.busy);
                let view = s.view.clone().unwrap();
                assert_eq!(
                    &view.transcript.messages()[2..],
                    &[
                        DialogueMessage::User("continue".into()),
                        DialogueMessage::Agent("До".into()),
                        steering,
                    ]
                );
                assert!(view.transcript.streaming_text().is_empty());
                assert!(!s.activity.queued.iter().any(|item| item.id == id));
                assert_eq!(s.activity.queued.len(), 2);

                let mut chat = ViewModel {
                    activity: s.activity.clone(),
                    ..ViewModel::default()
                };
                chat.sync(s.current, Some(&view), false, 0.);
                let agent = |row: &Row, wanted: &str| {
                    matches!(row, Row::Message(entry)
                        if matches!(&entry.item, TranscriptItem::Agent { text, .. } if text == wanted))
                };
                let pos = chat.rows.iter().position(|row| agent(row, "До")).unwrap();
                assert!(matches!(chat.rows[pos + 1], Row::Tool(..)));
                assert!(matches!(&chat.rows[pos + 2], Row::Message(entry)
                    if matches!(&entry.item, TranscriptItem::User { text, .. } if text == "edited follow-up")));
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
        let shown = final_state.view.unwrap().transcript;
        let messages = shown.messages();
        assert_eq!(messages.len(), 10);
        assert_eq!(
            messages[4],
            agentor_protocol::DialogueMessage::User("edited follow-up".into())
        );
        let mut desktop = Project::open(root, home)?;
        // Reopening shows the entries the live session showed.
        let (published, restored) = watch::channel(State::default());
        desktop.publish(&published);
        assert_eq!(
            restored
                .borrow()
                .view
                .as_ref()
                .unwrap()
                .transcript
                .entries(),
            shown.entries()
        );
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
        assert_eq!(settings(&desktop.sessions), initial);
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
        assert_eq!(desktop.current.transcript()?.messages().len(), 10);
        desktop
            .handle(Action::Rename(first, "Источник".into()), &tx)
            .await?;
        let original = desktop.current.transcript()?;
        let original_messages = original.messages();
        assert!(original_messages.len() > 2);
        assert!(
            desktop
                .handle(Action::Fork(first, RecordSeq(1)), &tx)
                .await
                .is_err()
        );
        let second = original
            .entries()
            .iter()
            .filter(|entry| matches!(entry.item, agentor_protocol::TranscriptItem::Agent { .. }))
            .map(|entry| entry.last)
            .next()
            .unwrap();
        desktop.handle(Action::Fork(first, second), &tx).await?;
        let fork = desktop.sessions.current().number;
        assert_eq!(
            desktop.current.transcript()?.messages(),
            original_messages[..2]
        );
        assert_ne!(first, fork);
        assert_eq!(desktop.current.permission_policy()?.mode(), elevated);
        desktop.handle(Action::Create("New".into()), &tx).await?;
        let new = desktop.sessions.current().number;
        desktop.handle(Action::Delete(new), &tx).await?;
        assert_ne!(desktop.sessions.current().number, new);
        desktop.handle(Action::Switch(first), &tx).await?;
        assert_eq!(desktop.current.permission_policy()?.mode(), elevated);
        desktop
            .handle(Action::Mode(agentor_runtime::PermissionMode::ReadOnly), &tx)
            .await?;
        assert_eq!(
            desktop.selected_choices()?.mode,
            agentor_runtime::PermissionMode::ReadOnly
        );
        assert_eq!(
            desktop.current.permission_policy()?.mode(),
            agentor_runtime::PermissionMode::ReadOnly
        );
        desktop.handle(Action::Mode(elevated), &tx).await?;
        assert_eq!(desktop.current.permission_policy()?.mode(), elevated);
        let saved = settings(&desktop.sessions);
        desktop.refresh_catalog()?;
        assert_eq!(desktop.state.entries.len(), 2);
        drop(desktop);
        // The history browser reads the same saved dialogue without a SessionHandle.
        let environment = test_environment(data)?;
        assert_eq!(
            agentor_runtime::project_data::saved_transcript(&environment, root, first)?.messages(),
            original_messages
        );
        let (mut restored, view) = cli(None)?;
        assert_eq!(restored.current().title, "Источник");
        assert_eq!(settings(&restored), saved);
        assert_eq!(
            view.session.transcript()?.last_reply(),
            Some("from-desktop")
        );
        assert_eq!(view.session.permission_policy()?.mode(), elevated);
        restored.switch(fork)?;
        drop((restored, view));
        let reopened = Project::open(root, home)?;
        assert_eq!(
            reopened.sessions.current().title,
            format!("Fork #{first} · {}", second.0)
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
                    view.view
                        .as_ref()
                        .unwrap()
                        .transcript
                        .messages()
                        .last()
                        .cloned(),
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
        let resumed = Project::launch(
            root,
            home,
            test_environment(data)?,
            LaunchSession::Resume(first),
        )?;
        assert_eq!(resumed.sessions.current().number, first);
        assert_eq!(resumed.current.transcript()?.messages(), original_messages);
        assert_eq!(resumed.state.entries.len(), 2);
        drop(resumed);

        let mut reopened = Project::open(root, home)?;
        reopened.handle(Action::Delete(first), &tx).await?;
        assert_eq!(reopened.sessions.current().number, fork);
        reopened.handle(Action::Delete(fork), &tx).await?;
        assert_eq!(reopened.state.entries.len(), 1);
        assert_ne!(reopened.sessions.current().number, fork);
        assert!(reopened.current.transcript()?.is_empty());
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
