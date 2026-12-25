//! Project-worker adapter. Poll summaries only: status consumes completed errors.
use agentor_desktop_model::agents::{Agent, Event, Props, inspection};
use agentor_protocol::{SessionCommand, SessionView};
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
            let instance = AgentInstanceId(id.clone());
            // Reports how the last turn failed, if it did.
            coordination.status(&instance).await?;
            let view = SessionView {
                state: coordination.agent_view(&instance)?.state,
                transcript: coordination.agent_transcript(&instance)?,
            };
            if let Some(agent) = props.agents.iter_mut().find(|agent| agent.id == id) {
                agent.inspection = Some(inspection(&view));
                agent.phase = view.state.phase;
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
