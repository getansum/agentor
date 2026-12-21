use gpui::{AssetSource, Result, SharedString, Styled};
use std::borrow::Cow;

pub const EDIT: &str = "icons/agentor-edit.svg";
const CHAT: &str = "icons/agentor-chat.svg";

pub struct Assets;

impl AssetSource for Assets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        if path == EDIT {
            return Ok(Some(Cow::Borrowed(include_bytes!("../icons/edit.svg"))));
        }
        if path == CHAT {
            return Ok(Some(Cow::Borrowed(include_bytes!("../icons/chat.svg"))));
        }
        gpui_component_assets::Assets.load(path)
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        let mut assets = gpui_component_assets::Assets.list(path)?;
        assets.extend(
            [EDIT, CHAT]
                .into_iter()
                .filter(|icon| icon.starts_with(path))
                .map(SharedString::from),
        );
        Ok(assets)
    }
}

pub fn edit_button(label: &'static str) -> gpui_component::button::Button {
    icon_button(label, EDIT)
}

pub fn chat_button() -> gpui_component::button::Button {
    icon_button("Open subagent chat", CHAT)
}

fn icon_button(label: &'static str, path: &'static str) -> gpui_component::button::Button {
    use gpui_component::Sizable;
    use gpui_component::button::{Button, ButtonVariants};
    Button::new(label)
        .ghost()
        .xsmall()
        .size(gpui::px(crate::theme::CONTROL))
        .icon(
            gpui_component::Icon::default()
                .path(path)
                .size(gpui::px(15.)),
        )
        .tooltip(label)
}
