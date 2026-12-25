//! Detects a model that keeps generating the same text. Small models can fall into such
//! a loop while they reason and leave it only at the output limit of the server.

/// The latest output examined. A loop is visible once it fills this window.
const WINDOW: usize = 16 * 1024;
/// How much new output passes between two examinations.
const STRIDE: usize = 2 * 1024;
/// Prose and code compress two to four times; a repeated passage much better.
const LOOP_RATIO: usize = 8;

/// Watches one streamed output. Feed it every fragment in order.
#[derive(Default)]
pub struct RepetitionDetector {
    recent: Vec<u8>,
    unexamined: usize,
}

impl RepetitionDetector {
    /// Adds a fragment. Returns true once the latest output only repeats itself.
    pub fn push(&mut self, fragment: &str) -> bool {
        self.recent.extend_from_slice(fragment.as_bytes());
        self.unexamined += fragment.len();
        if self.recent.len() < WINDOW || self.unexamined < STRIDE {
            return false;
        }
        self.unexamined = 0;
        self.recent.drain(..self.recent.len() - WINDOW);
        // The size of the compressed window measures how much of it is new.
        zstd::bulk::compress(&self.recent, 1)
            .is_ok_and(|compressed| compressed.len() * LOOP_RATIO <= WINDOW)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn detected_after(text: &str) -> Option<usize> {
        let mut detector = RepetitionDetector::default();
        let mut seen = 0;
        text.split_inclusive(' ').find_map(|fragment| {
            seen += fragment.len();
            detector.push(fragment).then_some(seen)
        })
    }

    #[test]
    fn a_repeated_passage_is_detected_and_varied_text_is_not() {
        let varied: String = (0..8000u64)
            .map(|n| format!("step{} ", n.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 40))
            .collect();
        assert_eq!(detected_after(&varied), None);
        // Source code of this repository, with its usual share of similar lines.
        assert_eq!(detected_after(include_str!("tests.rs")), None);

        let start = &varied[..10_000];
        let passage = &varied[20_000..21_300];
        let text = format!("{start}{}", passage.repeat(100));
        let at = detected_after(&text).expect("a loop");
        assert!(
            (WINDOW..start.len() + WINDOW + 2 * STRIDE).contains(&at),
            "{at}"
        );
    }

    #[test]
    fn a_short_repetition_is_not_a_loop() {
        assert_eq!(detected_after(&"again ".repeat(500)), None);
    }
}
