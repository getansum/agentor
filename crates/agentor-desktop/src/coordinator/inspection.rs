//! Read-only diagnostics bridge. No project or session command is dispatched here.
use super::Coordinator;
use crate::execution::{Execution, Intent};
use agentor_desktop_model::diagnostics::{
    Event,
    browser::{Query, Reply, Run, preview},
};
use agentor_diagnostics::{directory, inspection};
use gpui::{AppContext, Context, Entity, Window};
use std::io;

fn read(query: Query) -> io::Result<Reply> {
    let dir = directory()?;
    Ok(match query {
        Query::Runs => Reply::Runs(
            inspection::runs(&dir)?
                .into_iter()
                .map(|r| Run {
                    id: r.id,
                    number: r.number,
                    events: r.events,
                    has_content: r.has_content,
                    closed: r.closed,
                })
                .collect(),
        ),
        Query::Events(id) => Reply::Events(
            inspection::events(&dir, id)?
                .into_iter()
                .map(|e| Event {
                    seq: e.seq,
                    operation: e.operation,
                    parent: e.parent,
                    elapsed_us: e.elapsed_us,
                    name: e.name,
                    fields: e.fields,
                    has_content: e.has_content,
                })
                .collect(),
        ),
        Query::Compare { run, before, after } => {
            let old = inspection::content(&dir, run, before)?;
            let new = inspection::content(&dir, run, after)?;
            let changes = agentor_desktop_model::diagnostics::comparison::compare(&old, &new);
            Reply::Content(format!("Context diff · #{before} → #{after}\n\n{changes}"))
        }
        Query::Content(id, seq) => Reply::Content(preview(inspection::content(&dir, id, seq)?)),
    })
}

fn load(view: &Entity<Execution>, query: Query, cx: &mut Context<Coordinator>) {
    let ticket = view.update(cx, |v, cx| v.begin(query, cx));
    let view = view.downgrade();
    let job = cx.background_spawn(async move { read(query) });
    cx.spawn(async move |_, cx| {
        let result = job.await;
        let _ = view.update(cx, |v, cx| v.finish(ticket, result.ok(), cx));
    })
    .detach();
}
impl Coordinator {
    pub(super) fn inspect_runs(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        let view = cx.new(Execution::new);
        cx.subscribe_in(&view, w, |host, view, event: &Intent, w, cx| match *event {
            Intent::Back => {
                host.execution = None;
                if let Some(settings) = &host.settings {
                    settings.read(cx).focus(w);
                }
                cx.notify();
            }
            Intent::Load(query) => load(view, query, cx),
        })
        .detach();
        view.read(cx).focus(w);
        load(&view, Query::Runs, cx);
        self.execution = Some(view);
        cx.notify();
    }
}
