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
                setup::Event::Cancel => {
                    view.cancel_auth(cx);
                    return;
                }
                setup::Event::Refresh => ("Reloading the model list…", Job::Refresh),
                setup::Event::Open(key) => ("Saving your default model…", Job::Save(key.clone())),
                setup::Event::Connect { provider, url } => {
                    let status = if matches!(
                        provider,
                        setup::Provider::ChatGpt | setup::Provider::ZaiBrowser
                    ) {
                        "Finish signing in in your browser, then return here…"
                    } else {
                        "Checking the provider and loading models…"
                    };
                    if !view.start(status, cx) {
                        return;
                    }
                    let key = view.take_key(w, cx);
                    if matches!(
                        provider,
                        setup::Provider::ChatGpt | setup::Provider::ZaiBrowser
                    ) {
                        let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();
                        let (url_tx, url_rx) = tokio::sync::oneshot::channel();
                        let generation = view.begin_auth(cancel_tx);
                        cx.spawn_in(w, async move |view, cx| {
                            if let Ok(url) = url_rx.await {
                                let _ = view.update_in(cx, |view, _, cx| {
                                    view.auth_url(generation, url, cx)
                                });
                            }
                        })
                        .detach();
                        run_auth(
                            Job::Connect(*provider, url.clone(), key),
                            target.clone(),
                            cancel_rx,
                            url_tx,
                            generation,
                            w,
                            cx,
                        );
                    } else {
                        run(
                            Job::Connect(*provider, url.clone(), key),
                            target.clone(),
                            w,
                            cx,
                        );
                    }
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
        rt.block_on(job.execute(None))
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

fn run_auth(
    job: Job,
    directory: Option<PathBuf>,
    cancel: tokio::sync::oneshot::Receiver<()>,
    url: tokio::sync::oneshot::Sender<String>,
    generation: u64,
    w: &mut Window,
    cx: &mut Context<setup::Wizard>,
) {
    let task = cx.background_spawn(async move {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|_| {
                "Could not start provider setup. Restart Agentor and try again.".to_owned()
            })?;
        rt.block_on(async move {
            tokio::select! {
                result = job.execute(Some(url)) => result,
                _ = cancel => Err("Sign-in cancelled.".to_owned()),
            }
        })
    });
    cx.spawn_in(w, async move |view, cx| {
        let result = task.await;
        let _ = view.update_in(cx, |view, w, cx| {
            if !view.is_generation(generation) {
                return;
            }
            view.finish_auth();
            match result {
                Ok(None) => workspace(directory, w, cx),
                Ok(Some(state)) => view.catalog(state.connected, state.models, w, cx),
                Err(message) => view.fail(message, cx),
            }
        });
    })
    .detach();
}

impl Job {
    async fn execute(
        self,
        url_sender: Option<tokio::sync::oneshot::Sender<String>>,
    ) -> Result<Option<auth::Setup>, String> {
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
                    Zai => ("zai", Kind::Zai, Method::Key(key)),
                    ZaiBrowser => ("zai", Kind::Zai, Method::Zai),
                    Ollama => ("ollama", Kind::Ollama, Method::Anonymous),
                    LlamaCpp => ("llama-cpp", Kind::LlamaCpp, Method::Anonymous),
                };
                // Don't surface raw backend errors here: a URL or credential may appear in them.
                let options = auth::Login {
                    name,
                    kind,
                    url: &url,
                    account: "default",
                    method,
                    responses: false,
                    folder: None,
                };
                let result = if let Some(sender) = url_sender {
                    auth::login_with_url(options, move |url| {
                        let _ = sender.send(url.to_owned());
                    })
                    .await
                } else {
                    auth::login(options).await
                };
                if result.is_err() {
                    return Err(match provider {
                        ChatGpt | ZaiBrowser => "Sign-in was not completed. Retry in your browser and check that Agentor can save credentials on this device.",
                        OpenAi => "Could not save the connection. Check your API key and credential storage, then try again.",
                        Compatible | Zai => "Could not save the connection. Check the server address, API key, and credential storage.",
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
