use std::collections::BTreeSet;
use std::error::Error;
use std::fmt;

use crate::definition::{HookAction, HookDefinition, HookId};
use crate::event::Event;

/// Цепочка наблюдателей, породивших событие, от первого к непосредственному.
///
/// Пустая цепочка (`Default`) обозначает событие вне выполнения наблюдателя.
/// Для дочернего события используйте [`SelectedObserver::child_origin`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EventOrigin {
    observers: Vec<HookId>,
}

impl EventOrigin {
    pub fn observers(&self) -> &[HookId] {
        &self.observers
    }

    fn with_observer(&self, id: &HookId) -> Self {
        let mut origin = self.clone();
        origin.observers.push(id.clone());
        origin
    }
}

/// Неизменяемый снимок определений hooks, принадлежащий вызывающему коду.
#[derive(Debug, Default)]
pub struct HookRegistry {
    definitions: Vec<HookDefinition>,
}

impl HookRegistry {
    /// Проверяет уникальность ID и упорядочивает определения по `(priority, id)`.
    pub fn new(
        definitions: impl IntoIterator<Item = HookDefinition>,
    ) -> Result<Self, DuplicateHookId> {
        let mut definitions: Vec<_> = definitions.into_iter().collect();
        let mut ids = BTreeSet::new();
        for definition in &definitions {
            if !ids.insert(&definition.id) {
                return Err(DuplicateHookId {
                    id: definition.id.clone(),
                });
            }
        }
        definitions.sort_unstable_by(|a, b| (a.priority, &a.id).cmp(&(b.priority, &b.id)));
        Ok(Self { definitions })
    }

    /// Returns the validated definitions in registry order.
    pub fn definitions(&self) -> &[HookDefinition] {
        &self.definitions
    }

    /// Выбирает наблюдателей и собирает все применимые запреты в порядке реестра.
    ///
    /// Наблюдатель, уже встречающийся в цепочке события, пропускается. Проверка
    /// ограничений выполняется при любом происхождении события.
    pub fn evaluate<'a>(&'a self, event: &Event, origin: &'a EventOrigin) -> Evaluation<'a> {
        let mut observers = Vec::new();
        let mut restrictions = Vec::new();
        for definition in &self.definitions {
            match &definition.action {
                HookAction::Observe(observation)
                    if observation.matches(event)
                        && !origin.observers().contains(&definition.id) =>
                {
                    observers.push(SelectedObserver { definition, origin });
                }
                HookAction::DenyWrite { scope, reason } => {
                    if let Event::BeforeWrite(path) = event
                        && scope.matches(path)
                    {
                        restrictions.push(MatchedRestriction { definition, reason });
                    }
                }
                _ => (),
            }
        }
        let decision = if restrictions.is_empty() {
            RestrictionDecision::NoObjection
        } else {
            RestrictionDecision::Denied(restrictions)
        };
        Evaluation {
            observers,
            decision,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DuplicateHookId {
    pub id: HookId,
}

impl fmt::Display for DuplicateHookId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "duplicate hook ID: {}", self.id)
    }
}

impl Error for DuplicateHookId {}

#[derive(Debug)]
pub struct Evaluation<'a> {
    /// Наблюдатели события. Сам выбор не зависит от решения по ограничениям.
    pub observers: Vec<SelectedObserver<'a>>,
    pub decision: RestrictionDecision<'a>,
}

#[derive(Debug)]
pub struct SelectedObserver<'a> {
    definition: &'a HookDefinition,
    origin: &'a EventOrigin,
}

impl<'a> SelectedObserver<'a> {
    pub fn definition(&self) -> &'a HookDefinition {
        self.definition
    }

    /// Сохраняет предков и добавляет этого наблюдателя для всех его дочерних событий.
    pub fn child_origin(&self) -> EventOrigin {
        self.origin.with_observer(&self.definition.id)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum RestrictionDecision<'a> {
    /// Дополнительных запретов нет; обычные разрешения проверяет вызывающий код.
    NoObjection,
    Denied(Vec<MatchedRestriction<'a>>),
}

#[derive(Debug, PartialEq, Eq)]
pub struct MatchedRestriction<'a> {
    pub definition: &'a HookDefinition,
    pub reason: &'a str,
}
