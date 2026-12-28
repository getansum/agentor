//! Остановка процесса после каждой записи.
//!
//! Одна сессия проходит через все виды записей с настоящими писателями: ходы с
//! локальной моделью, вопросы, команды, очереди, цель, компакция, сценарий,
//! воркер и память. Затем для каждой фиксации по отдельности среда
//! возвращается к тому, что лежало бы на диске у процесса, убитого сразу после
//! неё, и сессия открывается заново обычным путём клиента.

use std::{collections::BTreeSet, error::Error, fs, path::Path, time::Duration};

use agentor_core::{DeletionPolicy, PermissionMode, PermissionPolicy, WorkspaceTrust};
use agentor_protocol::{
    AgentsPayload, AnswerQuestion, ContextPayload, DialoguePayload, EffectPayload, GoalPayload,
    MemoryPayload, Payload, QuestionAnswer, QueuePayload, Record, RecordKind, SessionCommand,
    SessionPhase, TeamPayload, TimelineUpdate, WorkflowPayload,
};
use agentor_storage::{ConversationId, EnvironmentRoot, Seq, StateKind};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
};

use crate::{
    BootstrapOptions, CommandResult, ExternalActionKind, InputKind, SessionHandle,
    application::{SessionServices, environment_at},
    goal::GoalTransition,
    interactive::{InteractiveSessions, LaunchSession, TurnChoices},
    workflow::{CloseMode, WorkflowCommand},
};

type Result<T = ()> = std::result::Result<T, Box<dyn Error>>;

const TIMEOUT: Duration = Duration::from_secs(20);
const SUMMARY: &str = "Earlier the notes were read.";
const AFTER: &str = "After the stop";
const WORKER: &str = "reader";
const ASSIGNMENT: &str = "Research the notes";
const DATABASE: &str = "environment.sqlite3";

/// Один запрос к локальной модели, ожидающий ответа.
struct Call {
    stream: TcpStream,
    body: Value,
}

impl Call {
    async fn accept(listener: &TcpListener) -> Result<Self> {
        let (mut stream, _) = tokio::time::timeout(TIMEOUT, listener.accept()).await??;
        let mut reader = BufReader::new(&mut stream);
        let mut length = 0;
        loop {
            let mut header = String::new();
            if reader.read_line(&mut header).await? == 0 {
                return Err("the request ended early".into());
            }
            if header == "\r\n" {
                break;
            }
            if let Some((name, value)) = header.split_once(':')
                && name.eq_ignore_ascii_case("content-length")
            {
                length = value.trim().parse()?;
            }
        }
        let mut body = vec![0; length];
        reader.read_exact(&mut body).await?;
        Ok(Self {
            stream,
            body: serde_json::from_slice(&body)?,
        })
    }

    async fn text(self, text: &str) -> Result {
        self.send(json!({"content":text}), "stop").await
    }

    async fn tool(self, name: &str, arguments: Value) -> Result {
        let id = format!("call-{}", self.messages().len());
        self.send(
            json!({"reasoning_content":"planned","content":"Working","tool_calls":[{
                "index":0,"id":id,"type":"function",
                "function":{"name":name,"arguments":arguments.to_string()}
            }]}),
            "tool_calls",
        )
        .await
    }

    async fn send(mut self, delta: Value, finish: &str) -> Result {
        let body = format!(
            "data: {}\n\ndata: [DONE]\n\n",
            json!({"choices":[{"index":0,"delta":delta,"finish_reason":finish}]})
        );
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        self.stream.write_all((head + &body).as_bytes()).await?;
        Ok(())
    }

    fn messages(&self) -> &[Value] {
        self.body["messages"].as_array().map_or(&[], Vec::as_slice)
    }

    fn is_worker(&self) -> bool {
        self.messages().iter().any(|message| {
            message["role"] == "user"
                && message["content"]
                    .as_str()
                    .is_some_and(|text| text.contains(ASSIGNMENT))
        })
    }
}

/// У каждого вызова инструмента в запросе ровно один результат, сразу за ним.
fn check_paired(messages: &[Value]) -> Result {
    let mut expected = BTreeSet::new();
    for message in messages {
        if message["role"] == "tool" {
            let id = message["tool_call_id"]
                .as_str()
                .ok_or("a result without a call")?;
            if !expected.remove(id) {
                return Err(format!("unexpected result of {id}").into());
            }
            continue;
        }
        if !expected.is_empty() {
            return Err(format!("calls without a result: {expected:?}").into());
        }
        for call in message["tool_calls"].as_array().into_iter().flatten() {
            expected.insert(call["id"].as_str().ok_or("a call without an id")?);
        }
    }
    expected
        .is_empty()
        .then_some(())
        .ok_or_else(|| format!("calls without a result: {expected:?}").into())
}

struct Project {
    directory: tempfile::TempDir,
    home: tempfile::TempDir,
}

impl Project {
    fn new(address: std::net::SocketAddr) -> Result<Self> {
        let project = Self {
            directory: tempfile::tempdir()?,
            home: tempfile::tempdir()?,
        };
        fs::write(project.root().join("notes.txt"), "notes\n")?;
        fs::write(
            project.root().join("plan.toml"),
            "[workflow]\nname='plan'\n[[steps]]\nid='build'\nagent='dev'\nprompt='Build'",
        )?;
        fs::write(
            project.root().join("config.toml"),
            format!(
                "[defaults]\nmodel='fixture/base'\n\
                 [providers.fixture]\ntype='openai-compatible'\n\
                 base_url='http://{address}/v1'\ndiscovery=false\napi_key='fixture'\n\
                 [providers.fixture.models.base]\nid='base'\ndeepseek_thinking=true\n"
            ),
        )?;
        Ok(project)
    }

    fn root(&self) -> &Path {
        self.directory.path()
    }

    fn launch(
        &self,
        environment: &Path,
        selection: LaunchSession,
    ) -> Result<(InteractiveSessions, SessionHandle)> {
        let (sessions, view) = InteractiveSessions::launch(
            BootstrapOptions {
                directory: self.root(),
                home: Some(self.home.path()),
                config_path: Some(Path::new("config.toml")),
                profile: None,
                policy: PermissionPolicy::new(
                    PermissionMode::ReadOnly,
                    DeletionPolicy::Deny,
                    WorkspaceTrust::Trusted,
                ),
            },
            SessionServices {
                environment: Some(environment_at(EnvironmentRoot::at(environment))?),
                ..Default::default()
            },
            None,
            true,
            selection,
        )?;
        Ok((sessions, view.session))
    }
}

/// Журнал фиксаций среды: ревизия диалога меняется один раз за транзакцию.
fn log_commits(environment: &Path) -> Result {
    rusqlite::Connection::open(environment.join(DATABASE))?.execute_batch(
        "CREATE TABLE commit_log (at INTEGER PRIMARY KEY, conversation TEXT, revision INTEGER, head INTEGER);
         INSERT INTO commit_log (conversation, revision, head)
             SELECT id, revision, head_seq FROM conversations;
         CREATE TRIGGER log_created AFTER INSERT ON conversations BEGIN
             INSERT INTO commit_log (conversation, revision, head)
                 VALUES (NEW.id, NEW.revision, NEW.head_seq); END;
         CREATE TRIGGER log_commit AFTER UPDATE OF revision ON conversations BEGIN
             INSERT INTO commit_log (conversation, revision, head)
                 VALUES (NEW.id, NEW.revision, NEW.head_seq); END;",
    )?;
    Ok(())
}

/// Среда процесса, убитого сразу после фиксации `at`.
fn cut(finished: &Path, at: i64, environment: &Path) -> Result {
    drop(EnvironmentRoot::at(environment).initialize()?);
    let database = environment.join(DATABASE);
    for suffix in ["", "-wal", "-shm"] {
        let path = environment.join(format!("{DATABASE}{suffix}"));
        if path.exists() {
            fs::remove_file(path)?;
        }
    }
    rusqlite::Connection::open(finished.join(DATABASE))?
        .execute("VACUUM INTO ?1", [database.to_str().ok_or("a UTF-8 path")?])?;
    let connection = rusqlite::Connection::open(&database)?;
    let states: Vec<String> = connection
        .prepare("SELECT DISTINCT kind FROM session_state")?
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    connection.execute_batch(&format!(
        "PRAGMA foreign_keys = OFF;
         BEGIN;
         DROP TRIGGER log_created;
         DROP TRIGGER log_commit;
         CREATE TEMP TABLE kept AS
             SELECT conversation, max(revision) AS revision, max(head) AS head
             FROM commit_log WHERE at <= {at} GROUP BY conversation;
         DELETE FROM session_records WHERE seq > coalesce(
             (SELECT head FROM kept WHERE conversation = conversation_id), 0);
         DELETE FROM session_state;
         -- The fixture starts without workspace preferences. In particular, a
         -- record-0 conversation must not inherit the mode chosen later.
         UPDATE session_focus SET model = NULL, mode = NULL;
         DELETE FROM conversations WHERE id NOT IN (SELECT conversation FROM kept);
         UPDATE conversations SET (revision, head_seq) =
             (SELECT revision, head FROM kept WHERE conversation = id);
         DROP TABLE commit_log;
         COMMIT;"
    ))?;
    let conversations: Vec<String> = connection
        .prepare("SELECT id FROM conversations")?
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    drop(connection);
    // Кэш состояния пишется в той же транзакции, что и записи, поэтому у
    // убитого процесса он равен собранному из них.
    let mut store = EnvironmentRoot::at(environment).open()?;
    let kinds: Vec<_> = states
        .iter()
        .map(StateKind::new)
        .collect::<std::result::Result<_, _>>()?;
    for conversation in conversations {
        store.rebuild_state(&ConversationId::new(conversation)?, &kinds)?;
    }
    Ok(())
}

fn send(text: &str) -> SessionCommand {
    SessionCommand::Send(text.into())
}

fn answer(question: agentor_protocol::QuestionId, text: &str) -> SessionCommand {
    SessionCommand::Answer(AnswerQuestion {
        question_id: question,
        answer: QuestionAnswer::Text(text.into()),
    })
}

/// Сценарий, в котором каждый писатель ленты что-то записал.
async fn scenario(
    listener: &TcpListener,
    sessions: &mut InteractiveSessions,
    session: &SessionHandle,
) -> Result {
    // Команды и подсказка посреди хода.
    let first = session.submit(send("Project decision storage: use SQLite"))?;
    let call = Call::accept(listener).await?;
    let edited = session.submit(send("draft"))?;
    let removed = session.submit(send("never sent"))?;
    let cancelled = session.submit(send("cancelled"))?;
    assert!(session.edit_queued(edited.id(), "second message".into()));
    assert!(session.remove_queued(removed.id()));
    assert!(session.cancel_command(cancelled.id()));
    session.steer("Look at the notes only".into(), vec![])?;
    call.tool("read", json!({"path":"notes.txt"})).await?;
    Call::accept(listener)
        .await?
        .text("The notes are read")
        .await?;
    first.wait().await?;
    Call::accept(listener).await?.text("Second answer").await?;
    edited.wait().await?;

    // Настройки и команда в ходе, который Desktop может возобновить.
    sessions.change_mode(PermissionMode::Bypass)?;
    let number = sessions.current().number;
    let turn = sessions.submit_recoverable_for_session(number, send("Run a command"), None)?;
    let call = Call::accept(listener).await?;
    call.tool("shell", json!({"script":"echo effect; exit 3"}))
        .await?;
    Call::accept(listener).await?.text("It failed").await?;
    turn.wait().await?;

    // Вопрос с ответом и вопрос, от которого отказались.
    for dismissed in [false, true] {
        let turn = session.send_message("Ask me".into())?;
        let call = Call::accept(listener).await?;
        call.tool("question", json!({"question":"Continue?"}))
            .await?;
        let CommandResult::WaitingForAnswer(question) = turn.wait().await? else {
            return Err("expected a question".into());
        };
        let turn = session.try_submit_foreground(answer(question.id, "yes"))?;
        let call = Call::accept(listener).await?;
        if dismissed {
            turn.cancel();
            assert!(turn.wait().await.is_err());
        } else {
            call.text("Continued").await?;
            turn.wait().await?;
        }
    }

    // Очереди клиентов.
    let waiting = session.pending_input();
    waiting.pause(true);
    let id = waiting.push(InputKind::Next, "typed ahead".into())?;
    waiting.push(InputKind::Next, "typed later".into())?;
    waiting.remove(id)?;
    sessions.queue_desktop_follow_up(
        number,
        send("follow up"),
        TurnChoices {
            mode: PermissionMode::ReadOnly,
            model: "fixture/base".into(),
            model_source: Default::default(),
            profile: None,
            effort: None,
        },
    )?;

    // Цель, компакция, сценарий, задача без исхода.
    session.set_goal("Ship it")?;
    session.transition_goal(GoalTransition::Cancel)?;
    session.install_summary(2.try_into()?, SUMMARY.into())?;
    session.clear_compaction()?;
    session.install_summary(2.try_into()?, SUMMARY.into())?;
    let build = agentor_workflows::StepId::new("build")?;
    session.workflow_command(WorkflowCommand::Open(Path::new("plan.toml")))?;
    session.workflow_command(WorkflowCommand::Apply(
        agentor_workflows::RunTransition::Start { step: build },
    ))?;
    session.workflow_command(WorkflowCommand::Close(CloseMode::DiscardUnfinished))?;
    let (_, execution) = session.register_turn_task()?;
    execution.start();
    drop(execution);

    // Воркер.
    let turn = session.send_message("Delegate it".into())?;
    let call = Call::accept(listener).await?;
    call.tool("agent_start", json!({"id":WORKER,"prompt":ASSIGNMENT}))
        .await?;
    for _ in 0..2 {
        let call = Call::accept(listener).await?;
        call.text("Reported").await?;
    }
    turn.wait().await?;
    session
        .runtime()
        .coordination()
        .wait(&crate::team::AgentInstanceId(WORKER.into()))
        .await?;
    Ok(())
}

/// Serve worker recovery and the owner turn independently of arrival order.
/// No worker can finish its model step until the caller has checked the cut.
async fn continue_after_cut(
    listener: &TcpListener,
    session: &SessionHandle,
    command: SessionCommand,
) -> Result<Value> {
    let coordination = session.coordination();
    let worker = crate::team::AgentInstanceId(WORKER.into());
    let has_worker = coordination.team().exists()
        && coordination
            .list()?
            .iter()
            .any(|agent| agent.member.instance_id == worker);
    let mut updates = session.subscribe()?;
    let turn = session.submit(command)?;
    let task = turn.task_key().identity();
    let settled = async {
        turn.wait().await?;
        if has_worker {
            coordination.wait(&worker).await?;
        }
        // Joining a turn only finishes the task handle. The separate monitor
        // must project its terminal state to the tape before comparing heads.
        while let Some(update) = updates.recv().await? {
            let state = match update {
                TimelineUpdate::Timeline(timeline) => timeline.state,
                TimelineUpdate::State(state) => *state,
                _ => continue,
            };
            if state
                .tasks
                .iter()
                .any(|entry| entry.id == task && entry.status.is_terminal())
            {
                return Ok(());
            }
        }
        Err::<(), Box<dyn Error>>("session closed before recording task completion".into())
    };
    tokio::pin!(settled);
    let mut owner = None;
    tokio::time::timeout(TIMEOUT, async {
        loop {
            tokio::select! {
                result = &mut settled => break result,
                call = Call::accept(listener) => {
                    let call = call?;
                    check_paired(call.messages())?;
                    if !call.is_worker() && owner.replace(call.body.clone()).is_some() {
                        return Err("unexpected extra owner request".into());
                    }
                    call.text("Done").await?;
                }
            }
        }
    })
    .await??;
    owner.ok_or_else(|| "the owner turn sent no request".into())
}

/// Последнее значение, которое `read` находит в записях.
fn last<'a, T>(records: &'a [Record], read: impl Fn(&'a Payload) -> Option<T>) -> Option<T> {
    records
        .iter()
        .rev()
        .find_map(|record| read(&record.payload))
}

/// Что записи говорят о вопросе: ждёт ответа, ответ записан или вопроса нет.
#[derive(Debug, PartialEq)]
enum Asked {
    Nothing,
    Waiting,
    Answered,
}

/// Вопрос остаётся, пока на него не ответили; ответ — пока продолжение не
/// дошло до ответа модели.
fn asked(records: &[Record]) -> Asked {
    records
        .iter()
        .fold(Asked::Nothing, |asked, record| match &record.payload {
            Payload::Dialogue(DialoguePayload::QuestionAsked(_)) => Asked::Waiting,
            Payload::Dialogue(DialoguePayload::QuestionAnswered(_)) => Asked::Answered,
            Payload::Dialogue(DialoguePayload::QuestionDismissed) => Asked::Nothing,
            Payload::Model(agentor_protocol::ModelPayload::StepCompleted(_))
                if asked == Asked::Answered =>
            {
                Asked::Nothing
            }
            _ => asked,
        })
}

/// Сессия, открытая после остановки, совпадает с записями до остановки, а
/// следующий ход уходит модели с правильной историей.
async fn check(
    project: &Project,
    environment: &Path,
    number: i64,
    records: &[Record],
    listener: &TcpListener,
) -> Result {
    let (sessions, session) = project.launch(environment, LaunchSession::Resume(number))?;
    let is = |matches: bool, what: &str| -> Result {
        matches
            .then_some(())
            .ok_or_else(|| format!("{what} changed").into())
    };

    let goal = last(records, |payload| match payload {
        Payload::Goal(GoalPayload::Changed(changed)) => Some(&changed.goal),
        _ => None,
    });
    is(
        session
            .goal()?
            .map(serde_json::to_value)
            .transpose()?
            .as_ref()
            == goal,
        "the goal",
    )?;

    let input = last(records, |payload| match payload {
        Payload::Queue(QueuePayload::InputSaved(saved)) => Some(&saved.state),
        _ => None,
    });
    let texts = |state: &Value, list: &str| -> Vec<String> {
        state[list]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|message| message["text"].as_str().map(str::to_owned))
            .collect()
    };
    let (paused, waiting) = session.pending_input().snapshot();
    let waiting: Vec<_> = waiting.into_iter().map(|message| message.text).collect();
    is(
        waiting
            == input
                .map(|state| texts(state, "messages"))
                .unwrap_or_default(),
        "the input queue",
    )?;
    is(paused || waiting.is_empty(), "the pause of the input queue")?;

    let follow_ups = last(records, |payload| match payload {
        Payload::Queue(QueuePayload::FollowUpsSaved(saved)) => {
            saved.state["waiting"].as_array().map(Vec::len)
        }
        _ => None,
    });
    is(
        sessions.desktop_follow_ups(number)?.len() == follow_ups.unwrap_or_default(),
        "the follow-ups",
    )?;

    let workflow = last(records, |payload| match payload {
        Payload::Workflow(WorkflowPayload::Closed(_)) => Some(false),
        Payload::Workflow(_) => Some(true),
        _ => None,
    });
    is(
        session.open_workflow()?.is_some() == workflow.unwrap_or_default(),
        "the workflow run",
    )?;

    let mode = last(records, |payload| match payload {
        Payload::Context(ContextPayload::SettingsSaved(saved)) => saved.settings["mode"].as_str(),
        _ => None,
    });
    let mode = match mode {
        None | Some("read-write") => PermissionMode::ReadWrite,
        Some("read-only") => PermissionMode::ReadOnly,
        Some("bypass") => PermissionMode::Bypass,
        Some(mode) => return Err(format!("unexpected mode {mode}").into()),
    };
    is(sessions.mode() == mode, "the mode")?;

    // Незавершённая попытка видна оператору, завершённая — нет. Исход хода
    // воркера известен и без записи координатора: он есть на ленте воркера.
    let tape = session.owner_tape().ok_or("a saved session")?;
    let mut open = BTreeSet::new();
    for record in records {
        match &record.payload {
            Payload::Effect(EffectPayload::Started(started)) => {
                open.insert(started.attempt.as_str());
            }
            Payload::Effect(EffectPayload::Finished(finished)) => {
                open.remove(finished.attempt.as_str());
            }
            Payload::Agents(AgentsPayload::Started(started)) => {
                let conversation = started.conversation.as_deref().ok_or("a saved worker")?;
                let worker = tape.tape_for(conversation)?.ok_or("the worker's tape")?;
                if !worker
                    .records_of(Seq(0), &[RecordKind::TurnEnded])?
                    .is_empty()
                    && let Some(attempt) = &record.attempt
                {
                    open.remove(attempt.as_str());
                }
            }
            _ => (),
        }
    }
    let recovery = session.recovery()?;
    let unsettled: BTreeSet<_> = recovery
        .unsettled
        .iter()
        .filter(|action| {
            !matches!(
                action.kind,
                ExternalActionKind::Turn | ExternalActionKind::ContinueTurn
            )
        })
        .map(|action| action.id.as_str())
        .collect();
    if unsettled != open {
        return Err(format!("unsettled effects: {unsettled:?}, recorded {open:?}").into());
    }

    let members = last(records, |payload| match payload {
        Payload::Team(TeamPayload::Saved(saved)) => saved.state["state"]["members"].as_object(),
        _ => None,
    });
    if let Some(members) = members {
        let team = session.runtime().coordination().team().members()?;
        let team: BTreeSet<_> = team
            .iter()
            .map(|member| member.instance_id.0.as_str())
            .collect();
        is(
            team == members.keys().map(String::as_str).collect(),
            "the team",
        )?;
    }

    // Открытие не запускает ход владельца. Воркеры могут возобновляться.
    let head = records
        .last()
        .map_or(Seq(0), |record| Seq(record.session.seq.0));
    is(
        tape.records_of(head, &[RecordKind::ModelStepStarted])?
            .is_empty(),
        "the owner opened a model step",
    )?;
    let phase = session.phase();
    let found = match &phase {
        SessionPhase::WaitingForAnswer(_) => Asked::Waiting,
        SessionPhase::AnswerRecorded(_) => Asked::Answered,
        SessionPhase::Idle => Asked::Nothing,
        phase => return Err(format!("opened as {phase:?}").into()),
    };
    if found != asked(records) {
        return Err(format!("the question: {found:?}, recorded {:?}", asked(records)).into());
    }
    let command = match phase {
        SessionPhase::WaitingForAnswer(question) => answer(question.id, "yes"),
        SessionPhase::AnswerRecorded(_) => SessionCommand::Resume,
        _ => send(AFTER),
    };
    let request = continue_after_cut(listener, &session, command).await?;

    let text = request.to_string();
    let compacted = last(records, |payload| match payload {
        Payload::Context(ContextPayload::CompactionInstalled(_)) => Some(true),
        Payload::Context(ContextPayload::CompactionCleared(_)) => Some(false),
        _ => None,
    })
    .unwrap_or_default();
    is(text.contains(SUMMARY) == compacted, "the compaction")?;
    if !compacted {
        for record in records {
            if let Payload::Dialogue(DialoguePayload::UserMessage(message)) = &record.payload {
                is(text.contains(&message.text), "the history")?;
            }
        }
    }

    // Память получила каждое наблюдение, записанное до остановки.
    let kinds = [
        RecordKind::MemoryCaptureQueued,
        RecordKind::MemoryCaptureDelivered,
    ];
    let captures = tape.records_of(Seq(0), &kinds)?;
    let delivered = captures
        .iter()
        .filter(|record| {
            matches!(
                record.payload,
                Payload::Memory(MemoryPayload::CaptureDelivered(_))
            )
        })
        .count();
    is(delivered * 2 == captures.len(), "the memory outbox")?;

    // Живая лента и лента, открытая ещё раз, — одно и то же.
    let live = session.transcript()?;
    drop((sessions, session));
    let (_sessions, session) = project.launch(environment, LaunchSession::Resume(number))?;
    is(session.transcript()? == live, "the transcript")
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_reopens_as_it_was_after_every_record() -> Result {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let project = Project::new(listener.local_addr()?)?;
    let finished = project.home.path().join("environment");
    environment_at(EnvironmentRoot::at(&finished))?;
    log_commits(&finished)?;
    let (mut sessions, session) = project.launch(&finished, LaunchSession::Default)?;
    let number = sessions.current().number;
    scenario(&listener, &mut sessions, &session).await?;
    let tape = session.owner_tape().ok_or("a saved session")?;
    drop((sessions, session));

    let records = tape.records(Seq(0))?;
    let recorded: BTreeSet<_> = records.iter().map(|record| record.kind.as_str()).collect();
    let missing: Vec<_> = RecordKind::ALL
        .iter()
        // Rewind records belong to a new conversation, not to the source
        // tape followed by this scenario.
        .filter(|&&kind| {
            !matches!(kind, RecordKind::RewindCreated | RecordKind::ReplyEdited)
                && !recorded.contains(kind.as_str())
        })
        .collect();
    assert!(missing.is_empty(), "the scenario records no {missing:?}");

    let commits: Vec<(i64, u64)> = rusqlite::Connection::open(finished.join(DATABASE))?
        .prepare(
            "SELECT at, (SELECT max(head) FROM commit_log AS own
                         WHERE own.conversation = ?1 AND own.at <= commit_log.at) AS seq
             FROM commit_log WHERE seq IS NOT NULL ORDER BY at",
        )?
        .query_map([tape.conversation().as_str()], |row| {
            Ok((row.get(0)?, row.get::<_, i64>(1)?.unsigned_abs()))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut failures = Vec::new();
    for (at, head) in commits {
        let stopped = tempfile::tempdir()?;
        let environment = stopped.path().join("environment");
        cut(&finished, at, &environment)?;
        let kept = records.partition_point(|record| record.session.seq.0 <= head);
        if let Err(error) = check(&project, &environment, number, &records[..kept], &listener).await
        {
            let kind = records[..kept].last().map(|record| record.kind.as_str());
            failures.push(format!("commit {at}, record {head} ({kind:?}): {error}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    Ok(())
}
