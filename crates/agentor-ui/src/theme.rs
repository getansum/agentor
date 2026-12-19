//! Logical pixels and colors from Agentor Desktop, Figma 3:24.
use gpui::{Div, div, prelude::*, px};

pub const PANEL: u32 = 0x181818;
pub const CANVAS: u32 = 0x1f1f1f;
pub const EDGE: u32 = 0x2b2b2b;
pub const RAISED: u32 = 0x313131;
pub const TEXT: u32 = 0xcccccc;
pub const DIM: u32 = 0x9d9d9d;
pub const MUTED: u32 = 0xb5b5b5;
pub const ACCENT: u32 = 0x4daafc;
pub const SELECTED: u32 = 0x04395e;
pub const FOCUS: u32 = 0x0078d4;
pub const AMBER: u32 = 0xe2c08d;
pub const CONTROL: f32 = 22.;
pub const SESSION: f32 = 26.;
pub const RAIL: f32 = 48.;
pub const SIDE: f32 = 244.;
pub const ACTIVITY: f32 = 392.;
pub const COLUMN: f32 = 660.;
pub const HEADER: f32 = 34.;
pub const TAB: f32 = 28.;
pub const STATUS: f32 = 24.;

pub fn row(height: f32) -> Div {
    div()
        .flex()
        .items_center()
        .flex_shrink_0()
        .gap(px(6.))
        .h(px(height))
}
pub fn card(outline: u32) -> Div {
    div()
        .p(px(10.))
        .rounded(px(5.))
        .border_1()
        .border_color(gpui::rgb(outline))
        .bg(gpui::rgb(CANVAS))
        .text_size(px(12.))
        .line_height(px(17.))
}

pub fn heading() -> Div {
    div()
        .text_size(px(15.))
        .line_height(px(21.))
        .font_weight(gpui::FontWeight::SEMIBOLD)
}
