use serde::{Deserialize, Serialize};
use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Mutex, MutexGuard};

use crate::board::Board;
use crate::{
    AgentIdentityId, AgentInstanceId, AgentProfileId, TeamError, TeamId, WorkGoal, WorkItem,
    WorkItemId, WorkItemSpec, WorkOutcome, WorkRequirement,
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Member {
    pub instance_id: AgentInstanceId,
    pub profile_id: AgentProfileId,
    pub identity_id: Option<AgentIdentityId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectMessage {
    pub from: AgentInstanceId,
    pub to: AgentInstanceId,
    pub body: String,
}

/// Владеет состоянием одной команды в памяти. Для совместного доступа используйте `Arc<Team>`.
/// Идентификаторы участников в операциях обозначают вызывающую сторону; её проверяет runtime.
/// Если внутренняя блокировка отравлена, операции над состоянием возвращают `TeamError::Unavailable`.
pub struct Team {
    id: TeamId,
    goal: String,
    coordinator: AgentInstanceId,
    state: Mutex<State>,
    changed: tokio::sync::watch::Sender<()>,
    save: Option<Box<SaveTeam>>,
    current_goal: Option<Box<ReadGoal>>,
}

type ReadGoal = dyn Fn() -> Result<Option<WorkGoal>, TeamError> + Send + Sync;
type SaveTeam = dyn Fn(&TeamSnapshot) -> Result<(), TeamError> + Send + Sync;

/// Opaque durable representation of a team. No live session or operation is included.
#[derive(Serialize, Deserialize)]
pub struct TeamSnapshot {
    id: TeamId,
    goal: String,
    coordinator: AgentInstanceId,
    state: State,
}

#[derive(Clone, Serialize, Deserialize)]
struct State {
    members: BTreeMap<AgentInstanceId, Membership>,
    board: Board,
    // A submission is immutable until accepted or returned for rework. A new
    // coordinator session must see the submitted artifacts again after restore.
    #[serde(skip)]
    presented: BTreeSet<WorkItemId>,
    #[serde(default)]
    notes: BTreeMap<WorkItemId, String>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Membership {
    member: Member,
    inbox: VecDeque<DirectMessage>,
    #[serde(default)]
    delivery: u64,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pending: BTreeMap<u64, Vec<DirectMessage>>,
}

impl Team {
    /// Создаёт команду и сразу регистрирует координатора как участника.
    pub fn new(id: TeamId, goal: String, coordinator: Member) -> Self {
        let coordinator_id = coordinator.instance_id.clone();
        Self {
            id,
            goal,
            coordinator: coordinator_id.clone(),
            state: Mutex::new(State {
                members: BTreeMap::from([(coordinator_id, Membership::new(coordinator))]),
                board: Board::default(),
                presented: BTreeSet::new(),
                notes: BTreeMap::new(),
            }),
            save: None,
            changed: Default::default(),
            current_goal: None,
        }
    }

    /// Installs a synchronous persistence callback and commits the initial state.
    pub fn with_persistence(
        mut self,
        save: impl Fn(&TeamSnapshot) -> Result<(), TeamError> + Send + Sync + 'static,
    ) -> Result<Self, TeamError> {
        save(&self.capture(&*self.state()?))?;
        self.save = Some(Box::new(save));
        Ok(self)
    }

    /// Restores a previously saved snapshot. Mutations commit before becoming visible.
    pub fn restore(
        snapshot: TeamSnapshot,
        save: impl Fn(&TeamSnapshot) -> Result<(), TeamError> + Send + Sync + 'static,
    ) -> Self {
        Self {
            id: snapshot.id,
            goal: snapshot.goal,
            coordinator: snapshot.coordinator,
            state: Mutex::new(snapshot.state),
            changed: Default::default(),
            save: Some(Box::new(save)),
            current_goal: None,
        }
    }

    /// Reads the owning session's goal rather than persisting another copy on the team.
    pub fn with_goal_source(
        mut self,
        read: impl Fn() -> Result<Option<WorkGoal>, TeamError> + Send + Sync + 'static,
    ) -> Self {
        self.current_goal = Some(Box::new(read));
        self
    }

    pub fn current_goal(&self) -> Result<Option<WorkGoal>, TeamError> {
        self.current_goal.as_ref().map_or(Ok(None), |read| read())
    }

    fn capture(&self, state: &State) -> TeamSnapshot {
        TeamSnapshot {
            id: self.id.clone(),
            goal: self.goal.clone(),
            coordinator: self.coordinator.clone(),
            state: state.clone(),
        }
    }

    fn update<T>(
        &self,
        change: impl FnOnce(&mut State) -> Result<T, TeamError>,
    ) -> Result<T, TeamError> {
        let mut state = self.state()?;
        let result = if let Some(save) = &self.save {
            let mut next = self.capture(&state);
            let result = change(&mut next.state)?;
            save(&next)?;
            *state = next.state;
            result
        } else {
            change(&mut state)?
        };
        drop(state);
        self.changed.send_replace(());
        Ok(result)
    }

    /// Coalesced notification after a successful mutation. Subscribe before
    /// reading the board/inbox; always recheck the member's own state on wake.
    pub fn subscribe(&self) -> tokio::sync::watch::Receiver<()> {
        self.changed.subscribe()
    }

    pub fn id(&self) -> &TeamId {
        &self.id
    }

    pub fn goal(&self) -> &str {
        &self.goal
    }

    pub fn coordinator(&self) -> &AgentInstanceId {
        &self.coordinator
    }

    /// Регистрирует экземпляр. Повторная регистрация сохраняет участника и его почту.
    pub fn add_member(&self, member: Member) -> Result<(), TeamError> {
        self.update(
            |state| match state.members.entry(member.instance_id.clone()) {
                Entry::Vacant(entry) => {
                    entry.insert(Membership::new(member));
                    Ok(())
                }
                Entry::Occupied(entry) => Err(TeamError::MemberExists(entry.key().clone())),
            },
        )
    }

    /// Возвращает снимок состава в порядке ID экземпляров.
    pub fn members(&self) -> Result<Vec<Member>, TeamError> {
        Ok(self
            .state()?
            .members
            .values()
            .map(|membership| membership.member.clone())
            .collect())
    }

    /// Reopens the exact same identity without discarding its unread mail.
    pub fn admit_member(&self, member: Member) -> Result<(), TeamError> {
        match self.add_member(member.clone()) {
            Err(TeamError::MemberExists(id)) if id != self.coordinator => {
                if self
                    .state()?
                    .members
                    .get(&id)
                    .is_some_and(|entry| entry.member == member)
                {
                    Ok(())
                } else {
                    Err(TeamError::MemberExists(id))
                }
            }
            result => result,
        }
    }

    /// Ставит сообщение в очередь получателя, если оба адреса принадлежат команде.
    pub fn send_direct(&self, message: DirectMessage) -> Result<(), TeamError> {
        self.update(|state| {
            state.require_member(&message.from)?;
            state.inbox_mut(&message.to)?.push_back(message);
            Ok(())
        })
    }

    /// Забирает и удаляет самое раннее сообщение из очереди участника.
    pub fn receive_direct(
        &self,
        member: &AgentInstanceId,
    ) -> Result<Option<DirectMessage>, TeamError> {
        self.update(|state| Ok(state.inbox_mut(member)?.pop_front()))
    }

    /// Inspect queue depth without copying or acknowledging messages.
    pub fn unread(&self, member: &AgentInstanceId) -> Result<usize, TeamError> {
        Ok(self.state()?.inbox(member)?.len())
    }

    /// Reserve one FIFO prefix until the recipient's transcript commits. An
    /// oversized first message travels alone. Only the runtime owns receipts.
    pub fn reserve_mail(
        &self,
        member: &AgentInstanceId,
        batch: bool,
    ) -> Result<MailDelivery, TeamError> {
        self.update(|state| {
            let owner = state
                .members
                .get_mut(member)
                .ok_or_else(|| TeamError::UnknownMember(member.clone()))?;
            let inbox = &mut owner.inbox;
            let mut bytes = 0;
            let mut count = 0;
            for message in inbox.iter().take(if batch { 8 } else { 1 }) {
                bytes += message.body.len() + message.from.0.len() + message.to.0.len();
                if count > 0 && bytes > 8192 {
                    break;
                }
                count += 1;
            }
            let id = if count == 0 {
                None
            } else {
                owner.delivery = owner
                    .delivery
                    .checked_add(1)
                    .ok_or(TeamError::Persistence)?;
                Some(owner.delivery)
            };
            let messages: Vec<_> = inbox.drain(..count).collect();
            if let Some(id) = id {
                owner.pending.insert(id, messages.clone());
            }
            Ok(MailDelivery {
                id,
                messages,
                remaining: inbox.len(),
            })
        })
    }

    /// Reconcile after a checkpoint or on reopen. A crash before the transcript
    /// commit returns the missing prefix ahead of messages that arrived later.
    pub fn settle_mail(
        &self,
        member: &AgentInstanceId,
        receipts: impl Iterator<Item = u64>,
    ) -> Result<(), TeamError> {
        if self
            .state()?
            .members
            .get(member)
            .ok_or_else(|| TeamError::UnknownMember(member.clone()))?
            .pending
            .is_empty()
        {
            return Ok(());
        }
        self.update(|state| {
            let owner = state
                .members
                .get_mut(member)
                .ok_or_else(|| TeamError::UnknownMember(member.clone()))?;
            let mut missing = std::mem::take(&mut owner.pending);
            for id in receipts {
                missing.remove(&id);
            }
            for message in missing.into_values().flatten().rev() {
                owner.inbox.push_front(message);
            }
            Ok(())
        })
    }

    /// Возвращает копию самого раннего сообщения, не удаляя и не резервируя его.
    /// Возвращает `None` для пустой очереди или `UnknownMember` для неизвестного участника.
    pub fn peek_direct(
        &self,
        member: &AgentInstanceId,
    ) -> Result<Option<DirectMessage>, TeamError> {
        Ok(self.state()?.inbox(member)?.front().cloned())
    }

    /// Добавляет пункт. Зависимости должны уже находиться на доске, поэтому циклы невозможны.
    pub fn add_work_item(&self, spec: WorkItemSpec) -> Result<(), TeamError> {
        self.add_required_work_item(spec, WorkRequirement::Manual)
    }

    pub fn add_required_work_item(
        &self,
        spec: WorkItemSpec,
        requirement: WorkRequirement,
    ) -> Result<(), TeamError> {
        self.update(|state| state.board.add(spec, requirement, self.current_goal()?))
    }

    /// Возвращает снимок одного пункта по точному ID или `UnknownWorkItem`, если его нет.
    pub fn work_item(&self, id: &WorkItemId) -> Result<WorkItem, TeamError> {
        self.state()?.board.item(id).cloned()
    }

    /// Возвращает снимок доски в порядке ID пунктов.
    pub fn work_items(&self) -> Result<Vec<WorkItem>, TeamError> {
        Ok(self.state()?.board.list())
    }

    /// Present selected items from a single consistent snapshot to the coordinator.
    /// The callback returns its output and only the IDs whose full findings it presented.
    /// Background reads and internal goal checks do not count as review.
    pub fn present_board_page<T>(
        &self,
        coordinator: &AgentInstanceId,
        present: impl FnOnce(Vec<WorkItem>) -> (T, BTreeSet<WorkItemId>),
    ) -> Result<T, TeamError> {
        self.require_coordinator(coordinator)?;
        let mut state = self.state()?;
        let (output, ids) = present(state.board.list());
        for id in ids {
            if state.board.item(&id).is_ok_and(|work| {
                work.requirement == WorkRequirement::Research
                    && matches!(work.status, crate::WorkStatus::Submitted(_))
            }) {
                state.presented.insert(id);
            }
        }
        Ok(output)
    }

    /// Present the complete board to the coordinator for review.
    pub fn review_board(&self, coordinator: &AgentInstanceId) -> Result<Vec<WorkItem>, TeamError> {
        self.present_board_page(coordinator, |items| {
            let ids = items.iter().map(|work| work.spec.id.clone()).collect();
            (items, ids)
        })
    }

    /// Возвращает снимок открытых пунктов, у которых все зависимости успешно завершены,
    /// в порядке ID пунктов. Снимок не резервирует пункты.
    pub fn ready_work_items(&self) -> Result<Vec<WorkItem>, TeamError> {
        Ok(self.state()?.board.list_ready(self.current_goal()?))
    }

    /// Координатор атомарно назначает открытый пункт, когда все его зависимости выполнены.
    pub fn assign_work_item(
        &self,
        coordinator: &AgentInstanceId,
        item: &WorkItemId,
        assignee: &AgentInstanceId,
    ) -> Result<(), TeamError> {
        self.require_coordinator(coordinator)?;
        self.claim_work_item(assignee, item)
    }

    /// Координатор атомарно возвращает назначенный пункт в `Open`, не меняя его спецификацию.
    /// Для неизвестного пункта возвращает `UnknownWorkItem`, для неназначенного — `WorkItemUnavailable`.
    pub fn unassign_work_item(
        &self,
        coordinator: &AgentInstanceId,
        item: &WorkItemId,
    ) -> Result<(), TeamError> {
        self.require_coordinator(coordinator)?;
        self.update(|state| state.board.unassign(item))
    }

    /// Returns work to the board only for the expected owner. The host must hold
    /// the unpublished-item lock for implementation work.
    pub fn unassign_expected(
        &self,
        coordinator: &AgentInstanceId,
        item: &WorkItemId,
        assignee: &AgentInstanceId,
    ) -> Result<(), TeamError> {
        self.require_coordinator(coordinator)?;
        self.update(|state| {
            state.board.rework(item, assignee, self.current_goal()?)?;
            state.presented.remove(item);
            state.notes.remove(item);
            Ok(())
        })
    }

    /// Only the coordinator can dispatch an isolated implementation worker.
    pub fn assign_implementation(
        &self,
        coordinator: &AgentInstanceId,
        item: &WorkItemId,
        member: &AgentInstanceId,
    ) -> Result<(), TeamError> {
        self.require_coordinator(coordinator)?;
        self.update(|state| {
            state.require_member(member)?;
            state.board.assign(item, member, self.current_goal()?, true)
        })
    }

    /// Host callback after a normal coding result and its journal entry are saved.
    pub fn submit_implementation(
        &self,
        member: &AgentInstanceId,
        item: &WorkItemId,
    ) -> Result<(), TeamError> {
        self.update(|state| {
            state
                .board
                .submit_implementation(item, member, self.current_goal()?)
        })
    }

    pub fn accept_research(
        &self,
        coordinator: &AgentInstanceId,
        item: &WorkItemId,
        member: &AgentInstanceId,
    ) -> Result<(), TeamError> {
        self.require_coordinator(coordinator)?;
        if coordinator == member {
            return Err(TeamError::SelfReview(item.clone()));
        }
        self.update(|state| {
            let work = state.board.item(item)?;
            if work.requirement == WorkRequirement::Research && !state.presented.contains(item) {
                return Err(TeamError::ReviewRequired(item.clone()));
            }
            state
                .board
                .accept(item, member, self.current_goal()?, None)?;
            state.presented.remove(item);
            Ok(())
        })
    }

    /// Host callback after verifying the integrated changes.
    pub fn accept_publication(
        &self,
        coordinator: &AgentInstanceId,
        item: &WorkItemId,
        member: &AgentInstanceId,
        change_set: String,
    ) -> Result<(), TeamError> {
        self.require_coordinator(coordinator)?;
        self.update(|state| {
            state
                .board
                .accept(item, member, self.current_goal()?, Some(change_set))
        })
    }

    /// Accept an already published implementation after the host rechecked it
    /// against a newer revision. Never retarget a different goal or manual work.
    pub fn accept_rechecked_publication(
        &self,
        coordinator: &AgentInstanceId,
        item: &WorkItemId,
        member: &AgentInstanceId,
        change_set: String,
        revisions: (WorkGoal, WorkGoal),
    ) -> Result<(), TeamError> {
        self.require_coordinator(coordinator)?;
        let (old, current) = revisions;
        self.update(|state| {
            if self.current_goal()? != Some(current)
                || old.id != current.id
                || old.revision >= current.revision
                || change_set.starts_with("manual:")
            {
                return Err(TeamError::StaleWorkItem(item.clone()));
            }
            state
                .board
                .accept(item, member, Some(old), Some(change_set))?;
            state.board.item_mut(item)?.goal = Some(current);
            Ok(())
        })
    }

    /// Координатор атомарно возвращает пункт из `Failed` в `Open` и очищает ссылки
    /// на артефакты попытки. Спецификация сохраняется; зависимые пункты ждут `Completed`.
    /// Возвращает `NotCoordinator`, `UnknownWorkItem` или `WorkItemUnavailable`, если
    /// вызывающий не координатор, пункт неизвестен или его статус отличается от `Failed`.
    /// При отказе пункт остаётся без изменений.
    pub fn retry_work_item(
        &self,
        coordinator: &AgentInstanceId,
        item: &WorkItemId,
    ) -> Result<(), TeamError> {
        self.require_coordinator(coordinator)?;
        self.update(|state| {
            state.board.retry(item)?;
            state.notes.remove(item);
            Ok(())
        })
    }

    /// Участник атомарно забирает открытый пункт, когда все его зависимости выполнены.
    pub fn claim_work_item(
        &self,
        member: &AgentInstanceId,
        item: &WorkItemId,
    ) -> Result<(), TeamError> {
        self.update(|state| {
            state.require_member(member)?;
            if member == self.coordinator()
                && state.board.item(item)?.requirement == WorkRequirement::Research
            {
                return Err(TeamError::SelfReview(item.clone()));
            }
            state
                .board
                .assign(item, member, self.current_goal()?, false)
        })
    }

    /// Фиксирует исход попытки от исполнителя. `Failed` оставляет зависимые пункты заблокированными.
    pub fn finish_work_item(
        &self,
        member: &AgentInstanceId,
        item: &WorkItemId,
        outcome: WorkOutcome,
        artifacts: Vec<String>,
    ) -> Result<(), TeamError> {
        self.finish_with_note(member, item, outcome, artifacts, None)
    }

    pub fn finish_with_note(
        &self,
        member: &AgentInstanceId,
        item: &WorkItemId,
        outcome: WorkOutcome,
        mut artifacts: Vec<String>,
        note: Option<String>,
    ) -> Result<(), TeamError> {
        self.update(|state| {
            state.require_member(member)?;
            if state.board.item(item)?.requirement == WorkRequirement::Research
                && let Some(note) = &note
            {
                artifacts.push(note.clone());
            }
            state
                .board
                .finish(item, member, outcome, artifacts, self.current_goal()?)?;
            if let Some(note) = note {
                state.notes.insert(item.clone(), note);
            }
            Ok(())
        })
    }

    pub fn work_item_with_note(
        &self,
        id: &WorkItemId,
    ) -> Result<(WorkItem, Option<String>), TeamError> {
        let state = self.state()?;
        Ok((state.board.item(id)?.clone(), state.notes.get(id).cloned()))
    }

    pub fn work_items_with_notes(&self) -> Result<Vec<(WorkItem, Option<String>)>, TeamError> {
        let state = self.state()?;
        Ok(state
            .board
            .list()
            .into_iter()
            .map(|item| {
                let note = state.notes.get(&item.spec.id).cloned();
                (item, note)
            })
            .collect())
    }

    fn require_coordinator(&self, actor: &AgentInstanceId) -> Result<(), TeamError> {
        if actor != &self.coordinator {
            return Err(TeamError::NotCoordinator(actor.clone()));
        }
        Ok(())
    }

    fn state(&self) -> Result<MutexGuard<'_, State>, TeamError> {
        self.state.lock().map_err(|_| TeamError::Unavailable)
    }
}

impl State {
    fn require_member(&self, id: &AgentInstanceId) -> Result<(), TeamError> {
        self.members
            .get(id)
            .map(|_| ())
            .ok_or_else(|| TeamError::UnknownMember(id.clone()))
    }

    fn inbox(&self, id: &AgentInstanceId) -> Result<&VecDeque<DirectMessage>, TeamError> {
        self.members
            .get(id)
            .map(|membership| &membership.inbox)
            .ok_or_else(|| TeamError::UnknownMember(id.clone()))
    }

    fn inbox_mut(
        &mut self,
        id: &AgentInstanceId,
    ) -> Result<&mut VecDeque<DirectMessage>, TeamError> {
        self.members
            .get_mut(id)
            .map(|membership| &mut membership.inbox)
            .ok_or_else(|| TeamError::UnknownMember(id.clone()))
    }
}

impl Membership {
    fn new(member: Member) -> Self {
        Self {
            member,
            inbox: VecDeque::new(),
            pending: BTreeMap::new(),
            delivery: 0,
        }
    }
}

pub struct MailDelivery {
    pub id: Option<u64>,
    pub messages: Vec<DirectMessage>,
    pub remaining: usize,
}
