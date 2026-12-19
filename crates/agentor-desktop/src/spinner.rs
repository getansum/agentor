//! Fixed-width activity marker with the TUI's ten-frame, 120 ms cadence.
use gpui::{Animation, AnimationExt, IntoElement, div, prelude::*, px, rgb};
use std::time::Duration;

const FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

fn frame(progress: f32) -> &'static str {
    FRAMES[(progress * FRAMES.len() as f32) as usize % FRAMES.len()]
}

pub fn running(color: u32) -> impl IntoElement {
    div()
        .w(px(14.))
        .flex_shrink_0()
        .text_color(rgb(color))
        .text_size(px(14.))
        .with_animation(
            "running",
            Animation::new(Duration::from_millis(120 * FRAMES.len() as u64)).repeat(),
            |marker, progress| marker.child(frame(progress)),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cycles_through_all_frames_and_wraps() {
        for (index, expected) in FRAMES.iter().enumerate() {
            assert_eq!(frame((index as f32 + 0.5) / FRAMES.len() as f32), *expected);
        }
        assert_eq!(frame(1.), frame(0.));
    }
}
