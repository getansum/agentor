//! Routes first launch without constructing a workspace before both steps complete.
use crate::{Recorder, begin, coordinator, diagnostic_choice, setup};
use agentor_runtime::auth::{self, Kind, Method};
use gpui::{prelude::*, *};
use gpui_component::Root;
use std::path::PathBuf;

pub fn root(
    directory: Option<PathBuf>,
    prompt: Option<Recorder>,
    w: &mut Window,
    cx: &mut App,
) -> Entity<Root> {
    if let Some(guard) = prompt {
        let view = cx.new(|_| diagnostic_choice::Choice::default());
        w.subscribe(
            &view,
            cx,
            move |view, event: &diagnostic_choice::Continue, w, cx| {
                if let Err(error) = agentor_diagnostics::preference::save(event.0) {
                    view.update(cx, |view, cx| view.show_error(&error, cx));
                    return;
                }
                begin(event.0, &guard);
                let provider = provider_view(directory.clone(), w, cx);
                w.replace_root(cx, |w, cx| Root::new(provider, w, cx));
            },
        )
        .detach();
        cx.new(|cx| Root::new(view, w, cx))
    } else {
        let provider = provider_view(directory, w, cx);
        cx.new(|cx| Root::new(provider, w, cx))
    }
}

fn workspace(directory: Option<PathBuf>, w: &mut Window, cx: &mut App) {
    let folders = cx.new(|cx| coordinator::Folders::new(directory, w, cx));
    w.replace_root(cx, |w, cx| Root::new(folders, w, cx));
}

fn provider_view(
    directory: Option<PathBuf>,
    w: &mut Window,
    cx: &mut App,
) -> Entity<setup::Wizard> {
    let view = cx.new(|cx| setup::Wizard::new(w, cx, false));
    let target = directory.clone();
    w.subscribe(&view, cx, move |view, event: &setup::Event, w, cx| {
        view.update(cx, |view, cx| {
            let (status, job) = match event {
                setup::Event::Refresh => ("Reloading the model list…", Job::Refresh),
                setup::Event::Open(key) => ("Saving your default model…", Job::Save(key.clone())),
                setup::Event::Connect { provider, url } => {
                    let status = if *provider == setup::Provider::ChatGpt {
                        "Finish signing in in your browser, then return here…"
                    } else {
                        "Checking the provider and loading models…"
                    };
                    if !view.start(status, cx) {
                        return;
                    }
                    let key = view.take_key(w, cx);
                    run(
                        Job::Connect(*provider, url.clone(), key),
                        target.clone(),
                        w,
                        cx,
                    );
                    return;
                }
            };
            if view.start(status, cx) {
                run(job, target.clone(), w, cx);
            }
        });
    })
    .detach();
    view.update(cx, |view, cx| {
        if view.start("Reading saved settings…", cx) {
            run(Job::Read, directory, w, cx);
        }
    });
    view
}

enum Job {
    Read,
    Connect(setup::Provider, String, String),
    Refresh,
    Save(String),
}

fn run(job: Job, directory: Option<PathBuf>, w: &mut Window, cx: &mut Context<setup::Wizard>) {
    let task = cx.background_spawn(async move {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|_| {
                "Could not start provider setup. Restart Agentor and try again.".to_owned()
            })?;
        rt.block_on(job.execute())
    });
    cx.spawn_in(w, async move |view, cx| {
        let result = task.await;
        let _ = view.update_in(cx, |view, w, cx| match result {
            Ok(None) => workspace(directory, w, cx),
            Ok(Some(state)) => view.catalog(state.connected, state.models, w, cx),
            Err(message) => view.fail(message, cx),
        });
    })
    .detach();
}

impl Job {
    async fn execute(self) -> Result<Option<auth::Setup>, String> {
        match self {
            Self::Read => {
                let state = auth::setup(false).await.map_err(|_| "Could not read the global Agentor configuration. Check ~/.config/agentor/config.toml and restart Agentor.".to_owned())?;
                Ok((!state.ready).then_some(state))
            }
            Self::Connect(provider, url, key) => {
                use setup::Provider::*;
                let (name, kind, method) = match provider {
                    ChatGpt => ("chatgpt", Kind::OpenAi, Method::ChatGpt),
                    OpenAi => ("openai", Kind::OpenAi, Method::Key(key)),
                    Compatible => ("compatible", Kind::Compatible, Method::Key(key)),
                    Ollama => ("ollama", Kind::Ollama, Method::Anonymous),
                    LlamaCpp => ("llama-cpp", Kind::LlamaCpp, Method::Anonymous),
                };
                // Don't surface raw backend errors here: a URL or credential may appear in them.
                let result = auth::login(auth::Login {
                    name,
                    kind,
                    url: &url,
                    account: "default",
                    method,
                    responses: false,
                    folder: None,
                })
                .await;
                if result.is_err() {
                    return Err(match provider {
                        ChatGpt => "Sign-in was not completed. Retry in your browser and check that Agentor can save credentials on this device.",
                        OpenAi => "Could not save the connection. Check your API key and credential storage, then try again.",
                        Compatible => "Could not save the connection. Check the server address, API key, and credential storage.",
                        Ollama | LlamaCpp => "Could not connect. Check that the server is running and that its address is correct.",
                    }.into());
                }
                auth::setup(false).await.map(Some).map_err(|_| "The connection is saved, but the model list could not be read. Try reloading models.".into())
            }
            Self::Refresh => auth::setup(true).await.map(Some).map_err(|_| {
                "Could not reload models. Check your saved connection and try again.".into()
            }),
            Self::Save(key) => {
                auth::finish_setup(&key).await.map_err(|_| "Could not save your default model. Check that the model is still available and try again.".to_owned())?;
                Ok(None)
            }
        }
    }
}
