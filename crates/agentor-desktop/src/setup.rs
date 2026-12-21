//! Provider setup view. The startup adapter handles all I/O.
use crate::{theme::*, ui::icon};
use agentor_desktop_model::setup::Connection;
use gpui::{prelude::*, *};
use gpui_component::{
    Disableable, IconName,
    button::{Button, ButtonVariants},
    input::{Input, InputState},
    radio::Radio,
    select::{Select, SelectEvent, SelectState},
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Provider {
    ChatGpt,
    OpenAi,
    Compatible,
    Zai,
    ZaiBrowser,
    Ollama,
    LlamaCpp,
}

impl Provider {
    const ALL: [Self; 7] = [
        Self::ChatGpt,
        Self::OpenAi,
        Self::Compatible,
        Self::ZaiBrowser,
        Self::Zai,
        Self::Ollama,
        Self::LlamaCpp,
    ];

    fn card(self) -> (&'static str, &'static str, IconName, u32) {
        match self {
            Self::ChatGpt => ("ChatGPT", "Browser sign-in", IconName::Bot, 0x85dec2),
            Self::OpenAi => ("OpenAI", "API key", IconName::CircleUser, 0xb6a7fa),
            Self::Compatible => (
                "Compatible API",
                "Custom endpoint",
                IconName::Globe,
                0x8cbffa,
            ),
            Self::Zai => ("z.ai", "Coding Plan API key", IconName::Globe, 0x8cbffa),
            Self::ZaiBrowser => (
                "z.ai",
                "Coding Plan browser sign-in",
                IconName::Bot,
                0x8cbffa,
            ),
            Self::Ollama => (
                "Ollama",
                "Local model server",
                IconName::SquareTerminal,
                0xf4bc81,
            ),
            Self::LlamaCpp => (
                "llama.cpp",
                "Local inference server",
                IconName::Frame,
                0xf3a6c1,
            ),
        }
    }

    fn hint(self) -> &'static str {
        match self {
            Self::ChatGpt => "Continue in your browser. No API key needed.",
            Self::OpenAi => "Use a key from your OpenAI API account.",
            Self::Compatible => "Enter the provider's API base URL and key.",
            Self::Zai => "Use your GLM Coding Plan API key.",
            Self::ZaiBrowser => "Sign in to your z.ai Coding Plan in your browser.",
            Self::Ollama | Self::LlamaCpp => {
                "Start your local server and load a model before connecting."
            }
        }
    }

    fn url(self) -> Option<&'static str> {
        match self {
            Self::Compatible => Some("https://example.com/v1"),
            Self::Zai | Self::ZaiBrowser => Some("https://api.z.ai/api/coding/paas/v4"),
            Self::Ollama => Some("http://127.0.0.1:11434"),
            Self::LlamaCpp => Some("http://127.0.0.1:8080"),
            _ => None,
        }
    }

    fn needs_key(self) -> bool {
        matches!(self, Self::OpenAi | Self::Compatible | Self::Zai)
    }
}

pub enum Event {
    Connect { provider: Provider, url: String },
    Refresh,
    Cancel,
    Open(String),
}

pub struct Wizard {
    state: Connection,
    provider: Option<Provider>,
    url: Entity<InputState>,
    key: Entity<InputState>,
    select: Entity<SelectState<Vec<String>>>,
    status: &'static str,
    preview: bool,
    auth_url: Option<String>,
    cancel: Option<tokio::sync::oneshot::Sender<()>>,
    generation: u64,
}
impl EventEmitter<Event> for Wizard {}

impl Wizard {
    pub fn new(window: &mut Window, cx: &mut Context<Self>, preview: bool) -> Self {
        let select =
            cx.new(|cx| SelectState::new(Vec::<String>::new(), None, window, cx).searchable(true));
        cx.subscribe(&select, |this, _, event: &SelectEvent<Vec<String>>, cx| {
            if let SelectEvent::Confirm(Some(key)) = event
                && !this.state.busy
                && this.state.models.contains(key)
            {
                this.state.selected = Some(key.clone());
                cx.notify();
            }
        })
        .detach();
        Self {
            state: Connection::default(),
            provider: None,
            url: cx.new(|cx| InputState::new(window, cx)),
            key: cx.new(|cx| InputState::new(window, cx).masked(true)),
            select,
            status: "Reading saved settings…",
            preview,
            auth_url: None,
            cancel: None,
            generation: 0,
        }
    }

    pub fn auth_preview(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut wizard = Self::new(window, cx, true);
        wizard.provider = Some(Provider::ZaiBrowser);
        wizard.state.busy = true;
        wizard.status = "Finish signing in in your browser, then return here…";
        wizard.auth_url = Some("https://example.com/sign-in".into());
        let (cancel, _) = tokio::sync::oneshot::channel();
        wizard.cancel = Some(cancel);
        wizard
    }

    pub fn start(&mut self, status: &'static str, cx: &mut Context<Self>) -> bool {
        if self.preview || !self.state.start() {
            return false;
        }
        self.status = status;
        cx.notify();
        true
    }

    pub fn begin_auth(&mut self, cancel: tokio::sync::oneshot::Sender<()>) -> u64 {
        self.generation += 1;
        self.cancel = Some(cancel);
        self.generation
    }

    pub fn is_generation(&self, generation: u64) -> bool {
        self.generation == generation
    }

    pub fn auth_url(&mut self, generation: u64, url: String, cx: &mut Context<Self>) {
        if self.is_generation(generation) && self.cancel.is_some() {
            self.auth_url = Some(url);
            cx.notify();
        }
    }

    pub fn cancel_auth(&mut self, cx: &mut Context<Self>) {
        if let Some(cancel) = self.cancel.take() {
            let _ = cancel.send(());
        }
        self.generation += 1;
        self.auth_url = None;
        self.state.busy = false;
        cx.notify();
    }

    pub fn finish_auth(&mut self) {
        self.cancel = None;
        self.auth_url = None;
    }

    pub fn catalog(
        &mut self,
        connected: bool,
        models: Vec<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state.catalog(connected, models);
        self.select.update(cx, |select, cx| {
            select.set_items(self.state.models.clone(), window, cx);
            if let Some(key) = &self.state.selected {
                select.set_selected_value(key, window, cx);
            } else {
                select.set_selected_index(None, window, cx);
            }
        });
        if connected && self.provider.is_some() && !self.state.models.is_empty() {
            self.provider = None;
        }
        cx.notify();
    }

    pub fn fail(&mut self, message: String, cx: &mut Context<Self>) {
        self.state.busy = false;
        self.state.error = Some(message);
        cx.notify();
    }

    pub fn take_key(&mut self, window: &mut Window, cx: &mut Context<Self>) -> String {
        let key = self.key.read(cx).value().trim().to_owned();
        self.clear_key(window, cx);
        key
    }

    fn clear_key(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.key = cx.new(|cx| InputState::new(window, cx).masked(true));
    }

    fn choose(&mut self, provider: Provider, window: &mut Window, cx: &mut Context<Self>) {
        if self.state.busy {
            return;
        }
        self.provider = Some(provider);
        self.state.error = None;
        self.url.update(cx, |input, cx| {
            input.set_value(
                provider
                    .url()
                    .filter(|_| provider != Provider::Compatible)
                    .unwrap_or_default(),
                window,
                cx,
            )
        });
        self.clear_key(window, cx);
        cx.notify();
    }
}

pub(crate) fn option_card(
    title: &'static str,
    description: &'static str,
    symbol: IconName,
    tint: u32,
    selected: bool,
) -> Radio {
    Radio::new(title)
        .checked(selected)
        .w_full()
        .min_h(px(54.))
        .items_center()
        .gap_3()
        .px_3()
        .py_2()
        .rounded_lg()
        .border_1()
        .border_color(rgb(if selected { ACCENT } else { EDGE }))
        .bg(rgb(if selected { 0x1c2b38 } else { CANVAS }))
        .hover(|style| style.border_color(rgb(ACCENT)))
        .child(
            div()
                .debug_selector(move || title.into())
                .w_full()
                .flex()
                .items_center()
                .gap_3()
                .min_w_0()
                .child(
                    div()
                        .size(px(34.))
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded_md()
                        .bg(rgb(RAISED))
                        .text_color(rgb(tint))
                        .child(icon(symbol)),
                )
                .child(
                    // Measure text against the width left after the icon.
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .line_height(px(19.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(title),
                        )
                        .child(
                            div()
                                .debug_selector(move || description.into())
                                .text_size(px(12.))
                                .line_height(px(16.))
                                .text_color(rgb(MUTED))
                                .child(description),
                        ),
                ),
        )
}

pub fn frame(id: &'static str, step: &'static str, title: &'static str) -> (Stateful<Div>, Div) {
    (
        div()
            .id(id)
            .size_full()
            .overflow_y_scroll()
            .bg(rgb(CANVAS))
            .text_color(rgb(TEXT))
            .font_family("IBM Plex Sans")
            .text_size(px(14.))
            .line_height(px(20.)),
        div()
            .debug_selector(|| "setup-panel".into())
            .w_full()
            .max_w(px(570.))
            .flex()
            .flex_col()
            .gap_4()
            .p_6()
            .rounded_xl()
            .border_1()
            .border_color(rgb(RAISED))
            .bg(rgb(PANEL))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .text_size(px(11.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(ACCENT))
                            .child(step),
                    )
                    .child(
                        div()
                            .text_size(px(27.))
                            .line_height(px(34.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(title),
                    ),
            ),
    )
}

pub fn center(card: Div) -> Div {
    div()
        .min_h_full()
        .flex()
        .flex_col()
        .child(
            div()
                .w_full()
                .flex_shrink_0()
                .child(gpui_component::TitleBar::new()),
        )
        .child(
            div()
                .flex_grow()
                .flex_shrink_0()
                .w_full()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .p_6()
                .child(card.flex_shrink_0()),
        )
}

impl Render for Wizard {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (page, card) = frame(
            "provider-startup",
            "STEP 2 OF 2  ·  AI CONNECTION",
            "Connect to AI",
        );
        let busy = self.state.busy;
        let card = card
            .child(div().text_color(rgb(MUTED)).child("Connect a provider and choose the model Agentor will use by default."))
            .when(self.state.connected, |el| el.child(div().text_color(rgb(MUTED)).child(if self.state.models.is_empty() {
                "A connection is saved, but no available models were found. Check the provider or reload the list."
            } else { "A connection is saved. Choose your default model below." })))
            .when(!self.state.connected || self.provider.is_some(), |el| el.child(div().flex().flex_col().gap_2().children(
                Provider::ALL.chunks(2).map(|pair| {
                    div().flex().flex_shrink_0().gap_2().children(pair.iter().copied().map(|provider| {
                        let (title, description, symbol, tint) = provider.card();
                        div().flex_1().min_w_0().child(
                            option_card(title, description, symbol, tint, self.provider == Some(provider))
                                .disabled(busy)
                                .on_click(cx.listener(move |this, _, w, cx| this.choose(provider, w, cx))))
                    }))
                }))))
            .when(self.state.connected && self.provider.is_none(), |el| el.child(
                Button::new("another-provider").ghost().label("Choose another connection").disabled(busy)
                    .on_click(cx.listener(|this, _, w, cx| this.choose(Provider::ChatGpt, w, cx)))))
            .when_some(self.provider, |el, provider| el
                .when(self.cancel.is_none(), |el| el.child(div().text_color(rgb(MUTED)).child(provider.hint())))
                .when(provider.url().is_some(), |el| el.child(div().child("Server address").child(Input::new(&self.url).disabled(busy))))
                .when(provider.needs_key(), |el| el.child(div().child("API key").child(Input::new(&self.key).disabled(busy))))
                .when(self.cancel.is_none(), |el| el.child(Button::new("check-provider").primary().disabled(busy || self.preview)
                    .label(if matches!(provider, Provider::ChatGpt | Provider::ZaiBrowser) { "Open browser to sign in" } else { "Check connection" })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let url = this.url.read(cx).value().trim().to_owned();
                        if provider == Provider::Compatible && url.is_empty() {
                            this.fail("Enter the provider's API base URL.".into(), cx);
                        } else if provider.needs_key() && this.key.read(cx).value().trim().is_empty() {
                            this.fail("Enter an API key.".into(), cx);
                        } else if !this.state.busy {
                            cx.emit(Event::Connect { provider, url });
                        }
                    })))))
            .when(!self.state.models.is_empty(), |el| el.child(div().child("Default model")
                .child(Select::new(&self.select).placeholder("Select a model").disabled(busy))))
            .when(busy && self.cancel.is_none(), |el| el.child(div().text_color(rgb(MUTED)).child(self.status)))
            .when(self.cancel.is_some(), |el| el.child(
                div().flex().flex_col().gap_3().p_4().rounded_lg().border_1().border_color(rgb(EDGE)).bg(rgb(CANVAS))
                    .child(div().font_weight(FontWeight::SEMIBOLD).child("Waiting for browser sign-in"))
                    .child(div().text_color(rgb(MUTED)).child("Open the link in your browser or copy it into an incognito window. Return here after signing in."))
                    .when_some(self.auth_url.clone(), |el, url| {
                        let open_url = url.clone();
                        el.child(div().flex().items_center().gap_2()
                            .child(Button::new("auth-open").primary().label("Open browser").on_click(cx.listener(move |_, _, _, cx| cx.open_url(&open_url))))
                            .child(Button::new("auth-copy").label("Copy link").on_click(cx.listener(move |_, _, _, cx| cx.write_to_clipboard(ClipboardItem::new_string(url.clone()))))))
                    })
                    .child(div().flex().justify_start().child(Button::new("auth-cancel").ghost().label("Cancel sign-in").on_click(cx.listener(|_, _, _, cx| cx.emit(Event::Cancel)))))
            ))
            .when_some(self.state.error.clone(), |el, error| el.child(div().text_color(rgb(AMBER)).child(error)))
            .child(div().flex().justify_between().items_center().gap_3().border_t_1().border_color(rgb(EDGE)).pt_3()
                .child(Button::new("refresh-models").ghost().label("Reload models").disabled(busy || !self.state.connected || self.preview)
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(Event::Refresh))))
                .child(div().debug_selector(|| "open-agentor".into()).child(
                    Button::new("open-agentor").primary().label("Open Agentor")
                        .disabled(self.state.opened_model().is_none() || self.preview)
                        .on_click(cx.listener(|this, _, _, cx| {
                            if let Some(key) = this.state.opened_model() { cx.emit(Event::Open(key.to_owned())); }
                        })))));
        page.child(center(card))
    }
}

#[cfg(test)]
mod tests {
    use super::{Event, Wizard};
    use gpui::TestAppContext;
    use std::{cell::RefCell, rc::Rc};

    #[gpui::test]
    fn cancelled_sign_in_ignores_stale_url_and_allows_retry(cx: &mut TestAppContext) {
        cx.update(gpui_component::init);
        let (view, cx) = cx.add_window_view(|window, cx| Wizard::new(window, cx, false));
        cx.update(|_, cx| {
            view.update(cx, |view, cx| {
                assert!(view.start("Signing in", cx));
                let (sender, mut receiver) = tokio::sync::oneshot::channel();
                let first = view.begin_auth(sender);
                view.auth_url(first, "https://example.com/first".into(), cx);
                view.cancel_auth(cx);
                assert!(receiver.try_recv().is_ok());
                assert!(!view.state.busy);
                view.auth_url(first, "https://example.com/stale".into(), cx);
                assert!(view.auth_url.is_none());
                assert!(view.start("Retry", cx));
                let (sender, _receiver) = tokio::sync::oneshot::channel();
                let second = view.begin_auth(sender);
                assert!(!view.is_generation(first));
                view.auth_url(second, "https://example.com/second".into(), cx);
                assert_eq!(view.auth_url.as_deref(), Some("https://example.com/second"));
            })
        });
    }

    #[gpui::test]
    fn open_requires_an_available_model(cx: &mut TestAppContext) {
        cx.update(gpui_component::init);
        let opened = Rc::new(RefCell::new(None));
        let observed = opened.clone();
        let (view, cx) = cx.add_window_view(|window, cx| {
            window
                .subscribe(&cx.entity(), cx, move |_, event: &Event, _, _| {
                    if let Event::Open(model) = event {
                        *observed.borrow_mut() = Some(model.clone());
                    }
                })
                .detach();
            Wizard::new(window, cx, false)
        });
        cx.run_until_parked();
        for (title, label) in [
            ("ChatGPT", "Browser sign-in"),
            ("llama.cpp", "Local inference server"),
        ] {
            let card = cx.debug_bounds(title).unwrap();
            let text = cx.debug_bounds(label).unwrap();
            assert!(text.size.width > gpui::px(100.), "{label}: {text:?}");
            assert!(text.size.height <= gpui::px(32.), "{label}: {text:?}");
            assert!(card.contains(&text.center()), "{label}: {text:?}");
        }
        let button = cx.debug_bounds("open-agentor").unwrap().center();
        let panel = cx.debug_bounds("setup-panel").unwrap();
        assert!(panel.contains(&button));
        assert!(panel.contains(&cx.debug_bounds("llama.cpp").unwrap().bottom_right()));
        cx.simulate_click(button, Default::default());
        cx.run_until_parked();
        assert!(opened.borrow().is_none());

        cx.update(|window, cx| {
            view.update(cx, |view, cx| {
                view.catalog(true, vec!["ollama/fixture".into()], window, cx);
            })
        });
        cx.run_until_parked();
        let button = cx.debug_bounds("open-agentor").unwrap().center();
        cx.simulate_click(button, Default::default());
        cx.run_until_parked();
        assert_eq!(opened.borrow().as_deref(), Some("ollama/fixture"));
    }
}
