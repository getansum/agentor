//! Project-worker adapter. Poll summaries only: status consumes completed errors.
use agentor_desktop_model::agents::{Agent, Event, Props, inspection};
use agentor_protocol::SessionCommand;
use agentor_runtime::{
    SessionHandle,
    coordination::CoordinationError,
    team::{AgentInstanceId, LocalTeamError},
};

pub fn refresh(session: &SessionHandle, props: &mut Props) {
    let summaries = match session.coordination().list() {
        Ok(list) => list,
        Err(CoordinationError::Team(LocalTeamError::NoTeam)) => Vec::new(),
        Err(err) => {
            props.agents.clear();
            props.error = Some(err.to_string());
            return;
        }
    };
    props.error = None;
    props.agents = summaries
        .into_iter()
        .map(|summary| {
            let id = summary.member.instance_id.0;
            let profile = summary.member.profile_id.0;
            let phase = summary.phase;
            let inspection = props
                .agents
                .iter_mut()
                .find(|a| a.id == id && a.profile == profile && a.phase == phase)
                .and_then(|a| a.inspection.take());
            Agent {
                id,
                profile,
                phase,
                inspection,
            }
        })
        .collect();
}

/// The project publishes fresh summaries after dispatch (including errors).
pub async fn handle(
    session: &SessionHandle,
    props: &mut Props,
    event: Event,
) -> Result<(), Box<dyn std::error::Error>> {
    let coordination = session.coordination();
    match event {
        Event::Inspect(id) => {
            let status = coordination.status(&AgentInstanceId(id.clone())).await?;
            if let Some(agent) = props.agents.iter_mut().find(|agent| agent.id == id) {
                agent.inspection = Some(inspection(&status.snapshot));
                agent.phase = status.snapshot.phase;
            }
        }
        Event::Start { id, prompt } => {
            if prompt.trim().is_empty() {
                return Err("Enter a prompt for the agent".into());
            }
            coordination.start(&AgentInstanceId(id.clone()), SessionCommand::Send(prompt))?;
            if let Some(agent) = props.agents.iter_mut().find(|agent| agent.id == id) {
                agent.inspection = None;
            }
        }
        Event::Cancel(id) => coordination.cancel(&AgentInstanceId(id)).await?,
        Event::Close(id) => coordination.close(&AgentInstanceId(id))?,
    }
    Ok(())
}
