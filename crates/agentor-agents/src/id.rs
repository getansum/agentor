use serde::{Deserialize, Serialize};

/// Идентификатор профиля, который задаёт инструкции и настройки агента.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct AgentProfileId(pub String);

/// Постоянная идентичность агента, например `agentor/reviewer`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct AgentIdentityId(pub String);

/// Идентификатор экземпляра агента, уникальный среди участников команды.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct AgentInstanceId(pub String);

/// Идентификатор команды, который задаёт вызывающий код.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct TeamId(pub String);

/// Идентификатор пункта, уникальный в пределах доски команды.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct WorkItemId(pub String);
